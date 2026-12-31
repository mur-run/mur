//! `mur agent hitl releases [--shadow] [--json]` — what the approval reviewer
//! released (spec §9), or with `--shadow` what it would have decided next to
//! what the human answered.
//!
//! Reads files only, under the same lock and integrity check the gate uses,
//! so it works with the runtime stopped and never writes. Only rows signed by
//! the agent count: the reviewer's notes and the human's answers both live in
//! the agent-signed decision log, and an unsigned line there is not ours.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use mur_agent_runtime::hitl::integrity;
use mur_agent_runtime::hitl::undo_route::{UndoRoute, undo_route};
use mur_channel::ChannelStore;
use mur_common::agent::HITL_CHANNEL_FILE;
use mur_common::channel::{ChannelEvent, EventKind};
use mur_common::hitl::HitlResponse;
use mur_common::hitl::reviewer::verdict::SHADOW_PAYLOAD_KEY;
use mur_common::hitl::reviewer::{Decision, HitlShadowVerdict, ReviewerVerdict};
use mur_common::hitl::surface::{REVIEWER_SURFACE, is_human_surface};
use mur_common::identity::AgentIdentity;
use serde::Serialize;

use super::hitl_memory::human;
use super::resolve_mur_home;
use crate::a2a_dial::canonicalize_agent_name;

/// Printed for a plain `releases` with nothing to list.
const NO_RELEASES: &str = "no reviewer releases yet\n";
const NO_SHADOW_ROWS: &str = "no shadow verdicts yet — the shadow reviewer has not seen an \
                              eligible call\n";
/// Shown where the human never answered at the prompt (the turn ended, or
/// the call was settled without asking).
const NO_ANSWER: &str = "—";
/// Shown for `eligible_bytes: None`: the paths were over the sizing ceiling.
const OVER_CEILING: &str = "> ceiling";
/// Printed to stderr when signed shadow notes could not be parsed.
const UNREADABLE_NOTES: &str = "warning: {n} signed shadow verdict(s) could not be read by this \
                                version of MUR and are not listed";
/// The same for the reviewer's own releases.
const UNREADABLE_RELEASES: &str = "warning: {n} signed reviewer release(s) could not be read by \
                                   this version of MUR and are not listed";
const BYTE_UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB"];
const BYTE_STEP: f64 = 1024.0;

/// One shadow verdict joined to the human's answer for the same `hitl_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReleaseRow {
    pub hitl_id: String,
    /// When the shadow note was written.
    pub at: DateTime<Utc>,
    /// From the human's answer; the shadow note carries none.
    pub label: Option<String>,
    pub verdict: ReviewerVerdict,
    /// `Some(allow)` = a person answered at the prompt; `None` = nobody did.
    pub human: Option<bool>,
    pub eligible_bytes: Option<u64>,
    pub paths: Vec<String>,
    /// The model's §5.2 claim; with `verdict` it decides an honoured allow.
    pub matches_user_request: bool,
}

/// One call the reviewer itself released (`HitlResponse { surface: "reviewer" }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewerRelease {
    pub hitl_id: String,
    pub action_hash: String,
    pub at: Option<DateTime<Utc>>,
    pub label: Option<String>,
    /// The reviewer's reason; `None` on a row that carries no verdict.
    pub reason: Option<String>,
    pub turn: Option<String>,
    /// The model that released it, and the one an undo stops. `None` on a row
    /// that carries no verdict.
    pub model: Option<String>,
    /// The command that undoes it, by whether its turn has ended. `None` =
    /// no command does, and `undo_note` says why.
    pub undo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undo_note: Option<String>,
    /// `undo` restores the whole turn, not this release alone.
    pub turn_undo_only: bool,
    /// What `name_undo` decides from.
    #[serde(skip)]
    pub verdict: Option<ReviewerVerdict>,
    /// Files `mur agent turn undo` would leave alone, with why.
    pub not_restorable: Vec<String>,
}

pub(super) fn signed<'a>(
    channel_id: &'a str,
    events: &'a [ChannelEvent],
    pubkey: &'a [u8; 32],
) -> impl Iterator<Item = &'a ChannelEvent> + 'a {
    // require_sig = true: the decision log is only ever written signed.
    events
        .iter()
        .filter(move |e| mur_channel::sign::verify_one(channel_id, e, pubkey, true))
}

fn responses<'a>(
    channel_id: &'a str,
    events: &'a [ChannelEvent],
    pubkey: &'a [u8; 32],
) -> impl Iterator<Item = HitlResponse> + 'a {
    signed(channel_id, events, pubkey)
        .filter(|e| e.kind == EventKind::HitlResponse)
        .filter_map(|e| serde_json::from_value(e.payload.clone()).ok())
}

/// The newest signed answer from a human surface, by `hitl_id`.
pub(super) fn human_answers(
    channel_id: &str,
    events: &[ChannelEvent],
    pubkey: &[u8; 32],
) -> HashMap<String, HitlResponse> {
    let mut answers: HashMap<String, HitlResponse> = HashMap::new();
    for r in responses(channel_id, events, pubkey).filter(|r| is_human_surface(&r.surface)) {
        let newer = answers
            .get(&r.hitl_id)
            .is_none_or(|old| r.issued_at >= old.issued_at);
        if newer {
            answers.insert(r.hitl_id.clone(), r);
        }
    }
    answers
}

/// Every signed shadow verdict, newest first, joined by `hitl_id` to the
/// newest signed answer from a human surface. A machine answer (`auto`,
/// `policy`, `reviewer`) is not "what the human said".
pub fn shadow_rows(
    channel_id: &str,
    events: &[ChannelEvent],
    pubkey: &[u8; 32],
) -> Vec<ReleaseRow> {
    let answers = human_answers(channel_id, events, pubkey);
    let mut notes: Vec<(&ChannelEvent, HitlShadowVerdict)> = signed(channel_id, events, pubkey)
        .filter(|e| e.kind == EventKind::Note)
        .filter_map(|e| HitlShadowVerdict::from_payload(&e.payload).map(|v| (e, v)))
        .collect();
    // Newest first; `seq` breaks a tie between notes written in the same tick.
    notes.sort_by_key(|(e, _)| std::cmp::Reverse((e.ts, e.seq)));
    notes
        .into_iter()
        .map(|(e, v)| {
            let at = e.ts;
            let answer = answers.get(&v.hitl_id);
            ReleaseRow {
                at,
                label: answer.and_then(|a| a.label.clone()),
                human: answer.map(|a| a.allow),
                hitl_id: v.hitl_id,
                verdict: v.verdict,
                eligible_bytes: v.eligible_bytes,
                paths: v.paths,
                matches_user_request: v.matches_user_request,
            }
        })
        .collect()
}

/// Signed notes under the shadow key that this build cannot parse. They are
/// left out of the rows, so the count is reported rather than dropped.
pub fn unreadable_shadow_notes(
    channel_id: &str,
    events: &[ChannelEvent],
    pubkey: &[u8; 32],
) -> usize {
    signed(channel_id, events, pubkey)
        .filter(|e| e.kind == EventKind::Note)
        .filter(|e| e.payload.get(SHADOW_PAYLOAD_KEY).is_some())
        .filter(|e| HitlShadowVerdict::from_payload(&e.payload).is_none())
        .count()
}

/// Signed answers this build cannot parse that are, or may be, the reviewer's:
/// one that names another surface is not counted.
pub fn unreadable_releases(channel_id: &str, events: &[ChannelEvent], pubkey: &[u8; 32]) -> usize {
    signed(channel_id, events, pubkey)
        .filter(|e| e.kind == EventKind::HitlResponse)
        .filter(|e| {
            let surface = e.payload.get("surface").and_then(|s| s.as_str());
            surface.is_none_or(|s| s == REVIEWER_SURFACE)
        })
        .filter(|e| serde_json::from_value::<HitlResponse>(e.payload.clone()).is_err())
        .count()
}

/// Every signed `HitlResponse` the reviewer wrote, newest first.
pub fn reviewer_releases(
    channel_id: &str,
    events: &[ChannelEvent],
    pubkey: &[u8; 32],
) -> Vec<ReviewerRelease> {
    let mut rows: Vec<ReviewerRelease> = responses(channel_id, events, pubkey)
        .filter(|r| r.surface == REVIEWER_SURFACE)
        .map(|r| ReviewerRelease {
            hitl_id: r.hitl_id,
            action_hash: r.action_hash,
            at: r.issued_at,
            label: r.label,
            turn: r.reviewer_verdict.as_ref().and_then(|v| v.turn.clone()),
            model: r.reviewer_verdict.as_ref().map(|v| v.model_id.clone()),
            reason: r.reviewer_verdict.as_ref().map(|v| v.reason.clone()),
            undo: None,
            undo_note: None,
            turn_undo_only: false,
            verdict: r.reviewer_verdict,
            not_restorable: Vec::new(),
        })
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.at));
    rows
}

/// The newest release of each reviewer model in `turn`, as
/// `(model_id, hitl_id)`. An undo of the turn is evidence against each.
pub(super) fn released_in_turn(
    mur_home: &Path,
    agent: &str,
    turn: &str,
) -> Result<Vec<(String, String)>> {
    let Some(log) = read_log(mur_home, agent)? else {
        return Ok(Vec::new());
    };
    let mut found = std::collections::BTreeMap::new();
    for r in responses(&log.channel_id, &log.events, &log.pubkey)
        .filter(|r| r.allow && r.surface == REVIEWER_SURFACE)
    {
        if let Some(v) = r.reviewer_verdict
            && v.turn.as_deref() == Some(turn)
        {
            found.insert(v.model_id, r.hitl_id);
        }
    }
    Ok(found.into_iter().collect())
}

/// The releases on `log`, each with the undo that applies.
pub(super) fn named_releases(log: &Log, mur_home: &Path, agent: &str) -> Vec<ReviewerRelease> {
    let mut rows = reviewer_releases(&log.channel_id, &log.events, &log.pubkey);
    name_undo(&mut rows, agent, &mur_home.join("agents").join(agent));
    rows
}

/// Say which undo works for each row, or why none does.
fn name_undo(rows: &mut [ReviewerRelease], agent: &str, agent_home: &Path) {
    let store = mur_track::UndoStore::new(agent_home);
    for r in rows {
        let route = match &r.verdict {
            Some(v) => undo_route(agent_home, &r.hitl_id, v),
            None => UndoRoute::Release,
        };
        r.undo = route.command(agent, &r.hitl_id);
        r.undo_note = route.note();
        r.turn_undo_only = matches!(route, UndoRoute::Turn(_));
        let UndoRoute::Turn(turn) = &route else {
            continue;
        };
        r.not_restorable = store
            .load(turn)
            .ok()
            .flatten()
            .iter()
            .flat_map(|m| &m.entries)
            .filter(|e| e.kind == mur_track::undo::EntryKind::Skipped)
            .map(|e| {
                let why = e.reason.as_deref().unwrap_or("not saved");
                format!("{}: {why}", e.path.display())
            })
            .collect();
    }
}

/// The agent's verified decision log: its id, events and signing key.
pub(super) struct Log {
    pub(super) channel_id: String,
    pub(super) events: Vec<ChannelEvent>,
    pub(super) pubkey: [u8; 32],
}

/// The decision log's channel id from the agent's pointer file. `None` only
/// when there is no pointer file and no seal: the agent has never written a
/// decision. A pointer that is lost, empty, unreadable or names a log that is
/// not there is damage, and damage is an error, never an empty list.
fn pointed_channel(store: &ChannelStore, mur_home: &Path, agent: &str) -> Result<Option<String>> {
    let path = mur_home.join("agents").join(agent).join(HITL_CHANNEL_FILE);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if mur_agent_runtime::hitl::integrity::has_seal(mur_home, agent)? {
                anyhow::bail!(
                    "the decision-log pointer for '{agent}' ({}) is missing, but a log was written",
                    path.display()
                );
            }
            return Ok(None);
        }
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "cannot read the decision-log pointer for '{agent}' ({})",
                    path.display()
                )
            });
        }
    };
    let id = raw.trim();
    if id.is_empty() {
        anyhow::bail!(
            "the decision-log pointer for '{agent}' ({}) is empty",
            path.display()
        );
    }
    store.load_manifest(id).with_context(|| {
        format!(
            "the decision-log pointer for '{agent}' ({}) names channel {id}, which cannot be read",
            path.display()
        )
    })?;
    Ok(Some(id.to_string()))
}

/// The agent's verified decision log, or `None` when it has none yet. A log
/// that fails its integrity check is an error, never an empty list.
pub(super) fn read_log(mur_home: &Path, agent: &str) -> Result<Option<Log>> {
    let agent_home = mur_home.join("agents").join(agent);
    let store = ChannelStore::new(mur_home);
    let Some(channel_id) = pointed_channel(&store, mur_home, agent)? else {
        return Ok(None);
    };
    let pubkey = AgentIdentity::load_pubkey(&agent_home).with_context(|| {
        format!(
            "cannot load the signing identity for '{agent}' from {} to verify its decision log",
            agent_home.display()
        )
    })?;
    // Held until the events are loaded.
    let guard = integrity::read_lock(mur_home, &channel_id);
    if guard.is_none() {
        tracing::debug!(%channel_id, "decision-log lock unavailable; reading unlocked");
    }
    integrity::verify(mur_home, agent, &channel_id, &pubkey).map_err(|e| {
        anyhow::anyhow!(
            "the decision log for '{agent}' failed its integrity check: {}. To start a fresh \
             signed log: stop the agent, then run `mur channel repair {channel_id}` in a terminal.",
            e.reason
        )
    })?;
    let events = store.load_events(&channel_id)?;
    Ok(Some(Log {
        channel_id,
        events,
        pubkey,
    }))
}

pub fn cmd_hitl_releases(agent: &str, shadow: bool, skipped: bool, json: bool) -> Result<()> {
    let home = resolve_mur_home()?;
    let name = canonicalize_agent_name(&home, agent);
    let view = match (shadow, skipped) {
        (_, true) => View::Skipped,
        (true, false) => View::Shadow,
        (false, false) => View::Releases,
    };
    let (out, warning) = report_view(&home, &name, view, json, Utc::now())?;
    if let Some(w) = warning {
        eprintln!("{w}");
    }
    print!("{out}");
    Ok(())
}

/// Which list `releases` prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum View {
    Releases,
    Shadow,
    /// Shadow-skip spec §8: the skip / not-eligible records.
    Skipped,
}

#[cfg(test)]
fn report(
    mur_home: &Path,
    agent: &str,
    shadow: bool,
    json: bool,
    now: DateTime<Utc>,
) -> Result<(String, Option<String>)> {
    let view = if shadow { View::Shadow } else { View::Releases };
    report_view(mur_home, agent, view, json, now)
}

pub(super) fn report_view(
    mur_home: &Path,
    agent: &str,
    view: View,
    json: bool,
    now: DateTime<Utc>,
) -> Result<(String, Option<String>)> {
    let log = read_log(mur_home, agent)?;
    // No log yet = nothing to list; an empty event slice yields no rows.
    let (id, events, key) = match &log {
        Some(l) => (l.channel_id.as_str(), l.events.as_slice(), &l.pubkey),
        None => ("", &[][..], &[0u8; 32]),
    };
    // Warnings go to stderr in every mode: `--json` keeps stdout parseable,
    // and a script reading it still learns that rows were dropped.
    let mut warnings = Vec::new();
    let out = match view {
        View::Shadow | View::Skipped => {
            let bad = unreadable_shadow_notes(id, events, key);
            if bad > 0 {
                warnings.push(UNREADABLE_NOTES.replace("{n}", &bad.to_string()));
            }
            let bad = skip::unreadable_skip_notes(id, events, key);
            if bad > 0 {
                warnings.push(skip::UNREADABLE_SKIP_NOTES.replace("{n}", &bad.to_string()));
            }
            let skips = skip::skip_rows(id, events, key);
            if view == View::Skipped {
                if json {
                    serde_json::to_string_pretty(&skips)? + "\n"
                } else {
                    skip::render_skipped(&skips, now)
                }
            } else {
                let rows = shadow_rows(id, events, key);
                if json {
                    // Unchanged: scripts that read the verdict array keep working.
                    serde_json::to_string_pretty(&rows)? + "\n"
                } else if rows.is_empty() && skips.is_empty() {
                    NO_SHADOW_ROWS.into()
                } else {
                    let table = if rows.is_empty() {
                        String::new()
                    } else {
                        render_shadow(&rows, now)
                    };
                    table + &skip::coverage_line(rows.len(), &skips) + "\n"
                }
            }
        }
        View::Releases => {
            let bad = unreadable_releases(id, events, key);
            if bad > 0 {
                warnings.push(UNREADABLE_RELEASES.replace("{n}", &bad.to_string()));
            }
            let mut rows = reviewer_releases(id, events, key);
            name_undo(&mut rows, agent, &mur_home.join("agents").join(agent));
            if json {
                serde_json::to_string_pretty(&rows)? + "\n"
            } else if rows.is_empty() {
                NO_RELEASES.into()
            } else {
                render_releases(&rows, now)
            }
        }
    };
    let warning = (!warnings.is_empty()).then(|| warnings.join("\n"));
    Ok((out, warning))
}

fn yes_no(allow: bool) -> &'static str {
    if allow { "allow" } else { "deny" }
}

fn model(d: Decision) -> &'static str {
    match d {
        Decision::Allow => "allow",
        Decision::Ask => "ask",
    }
}

pub(super) fn size(bytes: Option<u64>) -> String {
    let Some(b) = bytes else {
        return OVER_CEILING.into();
    };
    let mut v = b as f64;
    let mut unit = 0;
    while v >= BYTE_STEP && unit + 1 < BYTE_UNITS.len() {
        v /= BYTE_STEP;
        unit += 1;
    }
    if unit == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", BYTE_UNITS[unit])
    }
}

/// A label for one table cell. Labels come from tool input, so control
/// characters (ANSI escapes, CR, LF) become visible `\u{..}` escapes and can
/// neither restyle the terminal nor fake a row.
/// Zero-width and bidi-control characters: invisible, yet able to reorder or
/// hide text in a table cell.
fn is_invisible_format(c: char) -> bool {
    matches!(c,
        '\u{061C}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

pub(super) fn printable(s: &str) -> String {
    s.chars()
        .flat_map(|c| {
            if c.is_control() || is_invisible_format(c) {
                c.escape_unicode().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}

fn render_shadow(rows: &[ReleaseRow], now: DateTime<Utc>) -> String {
    if rows.is_empty() {
        return NO_SHADOW_ROWS.into();
    }
    let mut out = format!(
        "{:<8}  {:<5}  {:<5}  {:<10}  WHAT\n",
        "WHEN", "MODEL", "YOU", "SIZE"
    );
    for r in rows {
        out += &format!(
            "{:<8}  {:<5}  {:<5}  {:<10}  {}\n",
            format!("{} ago", human(now - r.at)),
            model(r.verdict.decision),
            r.human.map(yes_no).unwrap_or(NO_ANSWER),
            size(r.eligible_bytes),
            printable(r.label.as_deref().unwrap_or(&r.hitl_id)),
        );
    }
    out
}

fn render_releases(rows: &[ReviewerRelease], now: DateTime<Utc>) -> String {
    let mut out = format!("{:<8}  WHAT\n", "WHEN");
    for r in rows {
        let when =
            r.at.map(|at| format!("{} ago", human(now - at)))
                .unwrap_or_else(|| NO_ANSWER.into());
        out += &format!(
            "{when:<8}  {}\n",
            printable(r.label.as_deref().unwrap_or(&r.hitl_id))
        );
        if let Some(why) = &r.reason {
            out += &format!("{:<8}  why:  {}\n", "", printable(why));
        }
        if let Some(undo) = &r.undo {
            out += &format!("{:<8}  undo: {}\n", "", printable(undo));
        }
        if let Some(note) = &r.undo_note {
            out += &format!("{:<8}  undo: none; {}\n", "", printable(note));
        }
        for f in &r.not_restorable {
            out += &format!("{:<8}  undo leaves alone: {}\n", "", printable(f));
        }
    }
    out
}

#[path = "hitl_releases_skip.rs"]
mod skip;

#[cfg(test)]
#[path = "hitl_releases_tests.rs"]
mod tests;
