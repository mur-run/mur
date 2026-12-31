//! `mur agent hitl <agent> undo` and `… reviewer-status` (reviewer spec §6, §8),
//! and what the Hub's reviewer block reads and writes (§7).

use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use chrono::{DateTime, Utc};
use mur_agent_runtime::hitl::store::ChannelDecisionStore;
use mur_common::config::Config;
use mur_common::hitl::reviewer::breaker::{BreakerTrigger, HitlReviewerBreakerTripped};
use mur_common::hitl::reviewer::config::{self, ReviewerConfig, ReviewerMode};
use mur_common::identity::AgentIdentity;
use mur_common::lock_file::{SentinelProbe, probe_sentinel};
use serde::Serialize;
use serde_json::json;

use super::hitl_releases::{
    Log, ReviewerRelease, named_releases, printable, read_log, signed, unreadable_releases,
};
use super::{load_profile_at, resolve_mur_home, save_profile, save_profile_pinned_held};
use crate::a2a_dial::{canonicalize_agent_name, dial_answer};

pub fn cmd_hitl_undo(agent: &str, hitl_id: &str, force: bool) -> Result<()> {
    let home = resolve_mur_home()?;
    let name = canonicalize_agent_name(&home, agent);
    let p = json!({ "hitl_id": hitl_id, "force": force });
    undo_release(&home, &name, p)?;
    println!("restored; the reviewer is now off for '{name}'");
    Ok(())
}

/// Restore one release's checkpoint. The runtime trips the breaker as well.
fn undo_release(home: &Path, agent: &str, p: serde_json::Value) -> Result<()> {
    dial_answer(home, agent, mur_common::hitl::HITL_UNDO_METHOD, p)?;
    Ok(())
}

/// [`undo_release`] for a caller whose list may be out of date (the Hub). The
/// runtime trips the breaker even when the turn has ended and nothing can be
/// restored, so a release that no longer has its own undo is not sent, and
/// `open_only` covers a turn that ends right after. A runtime from before
/// `open_only` ignores it; there the check here is all there is.
pub fn undo_open_release(home: &Path, agent: &str, hitl_id: &str) -> Result<()> {
    let log = read_log(home, agent)?.ok_or_else(|| anyhow!("'{agent}' has no decision log"))?;
    let release = named_releases(&log, home, agent)
        .into_iter()
        .find(|r| r.hitl_id == hitl_id)
        .ok_or_else(|| anyhow!("`{hitl_id}` is not a reviewer release"))?;
    match (&release.undo, release.turn_undo_only) {
        (Some(_), false) => undo_release(
            home,
            agent,
            json!({ "hitl_id": hitl_id, "open_only": true }),
        ),
        (Some(turn), true) => bail!(
            "nothing was undone and the reviewer was not stopped: that turn has ended. To undo \
             the whole turn, run `{turn}`"
        ),
        (None, _) => bail!(
            "nothing was undone and the reviewer was not stopped: {}",
            release.undo_note.unwrap_or_default()
        ),
    }
}

/// Undoing a whole turn undoes the reviewer's releases in it, so it trips the
/// breaker like `hitl undo` does (spec §8). Returns what to tell the user;
/// nothing when the reviewer released nothing in that turn. Never an error: a
/// trip that cannot be recorded must not stop the files being restored.
pub(super) fn trip_for_undone_turn(home: &Path, agent: &str, turn: &str) -> Vec<String> {
    trip_with(home, agent, turn, |model, hitl_id| {
        // A stopped agent's log is ours to write while we hold its sentinel;
        // otherwise its runtime is the only writer.
        let dir = home.join("agents").join(agent);
        if let SentinelProbe::Free(_held) = probe_sentinel(&dir) {
            let identity = AgentIdentity::load(&dir)?;
            let version = crate::channel_writer::read_key_version(&dir);
            return ChannelDecisionStore::new(
                home.to_path_buf(),
                agent.into(),
                Arc::new(identity),
                version,
            )
            .trip_reviewer(model, "", BreakerTrigger::UserUndo, Some(hitl_id));
        }
        let p = json!({
            "model_id": model,
            "trigger": BreakerTrigger::UserUndo,
            "hitl_id": hitl_id,
        });
        dial_answer(home, agent, mur_common::hitl::HITL_REVIEWER_TRIP_METHOD, p).map(|_| ())
    })
}

fn trip_with(
    home: &Path,
    agent: &str,
    turn: &str,
    record: impl Fn(&str, &str) -> Result<()>,
) -> Vec<String> {
    let releases = match super::hitl_releases::released_in_turn(home, agent, turn) {
        Ok(r) => r,
        Err(e) => {
            return vec![format!(
                "warning: cannot tell whether the reviewer released anything in this turn, so it \
                 was not switched off: {e:#}"
            )];
        }
    };
    releases
        .into_iter()
        .map(|(model, hitl_id)| {
            match record(&model, &hitl_id) {
                Ok(()) => format!("the reviewer ({model}) is now off for '{agent}'"),
                // `hitl undo` records the trip even after its turn has ended.
                Err(e) => format!(
                    "warning: the reviewer ({model}) is STILL ON for '{agent}': {e:#}\n\
                     to switch it off, start the agent and run \
                     `mur agent hitl {agent} undo {hitl_id}`; it will say the turn has ended, \
                     and `mur agent hitl {agent} reviewer-status` then shows the breaker tripped"
                ),
            }
        })
        .collect()
}

/// What the Hub's reviewer block shows.
#[derive(Debug, Clone, Serialize)]
pub struct ReviewerOverview {
    pub configured: ReviewerMode,
    /// The settings come from the global config. Setting a mode copies them
    /// into the agent's profile, and later global changes no longer reach it.
    pub inherited: bool,
    pub in_force: ReviewerMode,
    pub model: Option<String>,
    /// Why `shadow` / `on` would not run if chosen now; `None` = it would.
    pub shadow_blocked: Option<String>,
    pub on_blocked: Option<String>,
    pub trip: Option<ReviewerTrip>,
    /// Why the decision log cannot be read. Every release check counts that as
    /// tripped, and `releases` is then unknown, not empty.
    pub log_error: Option<String>,
    pub releases: Vec<ReviewerRelease>,
    /// Signed releases this version cannot read, so `releases` is incomplete.
    pub unreadable_releases: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReviewerTrip {
    pub at: DateTime<Utc>,
    pub trigger: BreakerTrigger,
}

pub fn reviewer_overview(home: &Path, agent: &str) -> Result<ReviewerOverview> {
    let cfg = configured(home, agent)?;
    let (_, profile) = load_profile_at(home, agent)?;
    let inherited = cfg.is_some() && profile.hitl.reviewer.is_none();
    let cfg = cfg.unwrap_or_default();
    let (log, log_error) = match read_log(home, agent) {
        Ok(log) => (log, None),
        Err(e) => (None, Some(format!("{e:#}"))),
    };
    let trip = match (&log, &cfg.model) {
        (Some(log), Some(model)) => last_trip(log, agent, model),
        _ => None,
    };
    Ok(ReviewerOverview {
        configured: cfg.mode,
        inherited,
        in_force: config::mode_in_force(Some(&cfg), home).0,
        shadow_blocked: blocked(&cfg, ReviewerMode::Shadow, home).map(|s| printable(&s)),
        on_blocked: blocked(&cfg, ReviewerMode::On, home).map(|s| printable(&s)),
        model: cfg.model.as_deref().map(printable),
        trip,
        log_error: log_error.map(|s| printable(&s)),
        unreadable_releases: log.as_ref().map_or(0, |l| {
            unreadable_releases(&l.channel_id, &l.events, &l.pubkey)
        }),
        releases: log.map_or_else(Vec::new, |l| {
            let rows = named_releases(&l, home, agent);
            rows.into_iter().map(shown).collect()
        }),
    })
}

/// `r` with the text a model or a file name supplied made safe to show: a
/// bidi control in it could make the list read as something else.
fn shown(mut r: ReviewerRelease) -> ReviewerRelease {
    for text in [&mut r.label, &mut r.reason, &mut r.model, &mut r.undo_note] {
        *text = text.as_deref().map(printable);
    }
    for f in &mut r.not_restorable {
        *f = printable(f);
    }
    r
}

/// Write the mode into the agent's profile. A mode that would not run is
/// refused, so the switch never shows a state that is not in force. The
/// profile's block wins whole, so an inherited global one is copied into it.
/// The profile lock covers the read as well, so an edit made meanwhile is kept.
pub fn set_reviewer_mode(home: &Path, agent: &str, mode: ReviewerMode) -> Result<()> {
    let (path, _) = load_profile_at(home, agent)?;
    let lock = crate::store::entitlements_pin::lock_for_profile(&path)?;
    let mut cfg = configured(home, agent)?.unwrap_or_default();
    if let Some(why) = blocked(&cfg, mode, home) {
        bail!(why);
    }
    cfg.mode = mode;
    let (path, mut profile) = load_profile_at(home, agent)?;
    profile.hitl.reviewer = Some(cfg);
    match &lock {
        Some(held) => save_profile_pinned_held(&path, &mut profile, held).map(|_| ()),
        None => save_profile(&path, &mut profile),
    }
}

/// A global config that cannot be read is an error when the agent inherits from
/// it: reading it as the defaults would let a mode switch save those defaults.
pub(super) fn configured(home: &Path, agent: &str) -> Result<Option<ReviewerConfig>> {
    let (_, profile) = load_profile_at(home, agent)?;
    let global = if profile.hitl.reviewer.is_some() {
        Config::default()
    } else {
        Config::try_load(&home.join("config.yaml")).map_err(|e| anyhow!("cannot read {e}"))?
    };
    Ok(config::resolved(&profile.hitl, &global))
}

fn blocked(cfg: &ReviewerConfig, mode: ReviewerMode, home: &Path) -> Option<String> {
    let cfg = ReviewerConfig {
        mode,
        ..cfg.clone()
    };
    config::mode_in_force(Some(&cfg), home).1
}

fn last_trip(log: &Log, agent: &str, model: &str) -> Option<ReviewerTrip> {
    signed(&log.channel_id, &log.events, &log.pubkey)
        .filter_map(|e| HitlReviewerBreakerTripped::from_payload(&e.payload).map(|t| (e.ts, t)))
        .filter(|(_, t)| t.applies_to(agent, model))
        .last()
        .map(|(at, t)| ReviewerTrip {
            at,
            trigger: t.trigger,
        })
}

pub fn cmd_reviewer_status(agent: &str) -> Result<()> {
    let home = resolve_mur_home()?;
    let name = canonicalize_agent_name(&home, agent);
    print!("{}", status(&home, &name)?);
    Ok(())
}

fn status(home: &Path, agent: &str) -> Result<String> {
    let Some(cfg) = configured(home, agent)? else {
        return Ok("reviewer: off (not configured)\n".into());
    };
    let word = |m| {
        serde_json::to_value(m)
            .ok()
            .and_then(|v| v.as_str().map(String::from))
    };
    let (mode, why) = config::mode_in_force(Some(&cfg), home);
    let mut out = format!("mode:   {}", word(mode).unwrap_or_default());
    if mode != cfg.mode {
        out += &format!(" (configured: {})", word(cfg.mode).unwrap_or_default());
    }
    out.push('\n');
    if let Some(why) = why {
        out += &format!("why:    {why}\n");
    }
    let Some(model) = &cfg.model else {
        return Ok(out);
    };
    out += &format!("model:  {model}\n");
    out += "sent:   your first message and this turn's, the command, and its directories; \
            secrets are redacted\n";
    out += &format!(
        "undo:   up to {} bytes per release\n",
        cfg.checkpoint_cap_bytes()
    );
    let trip = match read_log(home, agent) {
        // The same reading every release check gives it.
        Err(e) => {
            out += &format!(
                "breaker: counts as TRIPPED; the reviewer is not called: the decision log \
                 cannot be read: {e:#}\n"
            );
            return Ok(out);
        }
        Ok(log) => log.and_then(|l| last_trip(&l, agent, model)),
    };
    out += &match &trip {
        None => "breaker: not tripped\n".to_string(),
        Some(t) => format!(
            "breaker: TRIPPED {} ({}); the reviewer is not called\n",
            t.at.format("%Y-%m-%d %H:%M"),
            word_of(t.trigger)
        ),
    };
    Ok(out)
}

fn word_of(t: BreakerTrigger) -> String {
    serde_json::to_value(t)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "hitl_reviewer_tests.rs"]
mod tests;
