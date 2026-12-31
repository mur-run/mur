//! `/channels N --follow` — live-tail ANOTHER channel while you keep chatting
//! in your own.
//!
//! Work that MUR (or a fleet) delegates to this agent lands in a *shared*
//! channel, not the one this pane chats on — the pane's stream is turn-scoped
//! and only ever shows the task it dialed itself. Following that channel is how
//! the operator watches delegated work land, and spots a HITL gate, without
//! switching away from their own conversation (a switch only ever shows a disk
//! snapshot, and would then mix the operator's own turns into it).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::hitl::authority;
use anyhow::Result;
use chrono::{DateTime, Utc};
use mur_channel::ChannelStore;
use mur_common::channel::{ChannelActor, ChannelEvent, EventKind, RetractPayload, RetractReason};
use mur_common::hitl::asked::Asked;
use mur_common::hitl::shown::{inline, is_plain_id};
use mur_common::hitl::{HitlRequest, HitlResponse};

/// How often a followed channel is re-read. Each poll is one `metadata()` call
/// unless the log actually grew, so this is not a hot loop.
pub const POLL_INTERVAL: Duration = Duration::from_millis(700);

/// Longest event text carried into one transcript line.
const TEXT_MAX: usize = 400;

/// Milestone lines are conversation furniture, not a log dump — keep them
/// tighter than raw-follow lines.
const MILESTONE_MAX: usize = 160;

/// How a followed channel renders into transcript lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FollowMode {
    /// Every event, one line each (`/channels N --follow`) — the debug view.
    #[default]
    Raw,
    /// Transitions only: delegations, member completions, run outcomes, HITL.
    /// What the auto-armed fleet follow uses.
    Milestone,
}

/// A followed channel: a byte-length gate plus a `seq` cursor over its
/// append-only log.
pub struct Follow {
    pub channel_id: String,
    /// The handle that names this channel at `/channels`, fixed when the
    /// follow starts (`Handles::typeable`). If a neighbour minted during the
    /// follow lengthens it, the tag typed back is reported ambiguous with
    /// the current handles; it never names another channel.
    handle: String,
    /// NEXT `seq` to render — the dedup cursor. Starts one past the log's
    /// current head so following never replays history. ("One past" and not
    /// "highest rendered" because seq starts at 0: a follow armed on an empty
    /// channel must not eat that first event.)
    cursor: u64,
    /// Log size at the last poll. Unchanged size means nothing to parse.
    /// ponytail: re-parses the whole log when it grows; switch to a byte-offset
    /// seek if a followed channel ever gets long enough to notice.
    last_len: u64,
    pub next_poll: Instant,
    /// How events become lines (raw tail vs milestone transitions).
    pub mode: FollowMode,
    /// True when armed automatically by an in-flight `fleet_run` step rather
    /// than by the user — the auto follow is stopped when that step completes;
    /// a user-armed follow never is.
    pub auto: bool,
    /// Milestone mode only: when each delegated member's turn started
    /// (`Delegation` event ts), so its completion line carries an elapsed
    /// duration.
    delegated_at: HashMap<String, DateTime<Utc>>,
}

impl Follow {
    /// Start following `channel_id` from its current head.
    pub fn start(home: &Path, channel_id: &str, handle: &str, now: Instant) -> Result<Self> {
        let store = ChannelStore::new(home);
        let evs = store.load_events(channel_id)?;
        Ok(Self {
            channel_id: channel_id.to_string(),
            handle: handle.to_string(),
            cursor: evs.last().map(|e| e.seq + 1).unwrap_or(0),
            last_len: log_len(&store, channel_id),
            next_poll: now + POLL_INTERVAL,
            mode: FollowMode::Raw,
            auto: false,
            delegated_at: HashMap::new(),
        })
    }

    /// Start following `channel_id` in milestone mode, armed by the TUI itself
    /// when a delegated `fleet_run` step begins. Infallible on purpose: the
    /// fleet's channel may not exist yet at arm time (the run's first event
    /// creates it), so a missing log reads as an empty one and the cursor
    /// starts at whatever head exists.
    pub fn start_auto(home: &Path, channel_id: &str, handle: &str, now: Instant) -> Self {
        let store = ChannelStore::new(home);
        let cursor = store
            .load_events(channel_id)
            .ok()
            .and_then(|evs| evs.last().map(|e| e.seq + 1))
            .unwrap_or(0);
        Self {
            channel_id: channel_id.to_string(),
            handle: handle.to_string(),
            cursor,
            last_len: log_len(&store, channel_id),
            next_poll: now + POLL_INTERVAL,
            mode: FollowMode::Milestone,
            auto: true,
            delegated_at: HashMap::new(),
        }
    }

    /// Display tag for transcript lines: the handle that names this channel
    /// at `/channels`. Not a fixed-width prefix of the id — a followed
    /// channel is often a fleet's, and those share their first characters.
    pub fn tag(&self) -> String {
        self.handle.clone()
    }

    /// Lines for events that landed since the last poll, oldest-first. Empty
    /// when nothing landed.
    pub fn drain(&mut self, home: &Path, now: Instant) -> Result<Vec<String>> {
        self.next_poll = now + POLL_INTERVAL;
        let store = ChannelStore::new(home);
        let len = log_len(&store, &self.channel_id);
        if len == self.last_len {
            return Ok(Vec::new());
        }
        self.last_len = len;
        let evs = store.load_events(&self.channel_id)?;
        let requested = requested_ids(&evs);
        let mut out = Vec::new();
        let cursor = self.cursor;
        let is_new_request = |e: &ChannelEvent| e.seq >= cursor && e.kind == EventKind::HitlRequest;
        let vouched = if evs.iter().any(is_new_request) {
            authority::router_requests(home, &self.channel_id, &evs)
        } else {
            HashSet::new()
        };
        for (i, ev) in evs.iter().enumerate().filter(|(_, e)| e.seq >= cursor) {
            self.cursor = ev.seq + 1;
            // The line offers the approve command, and that answers the
            // router's request with this id, not whatever this one says.
            if ev.kind == EventKind::HitlRequest && !vouched.contains(&i) {
                out.push(format!(
                    "⟨{}⟩ {}",
                    self.tag(),
                    authority::UNVERIFIED_REQUEST
                ));
                continue;
            }
            // Retract spec §4.4: follow hides retracts in both modes. The
            // withdrawn line was already printed live; history readers
            // (replay, model context) are where the withdrawal takes effect.
            if ev.kind == EventKind::Retract {
                continue;
            }
            match self.mode {
                FollowMode::Raw => out.push(format!(
                    "⟨{}⟩ {}",
                    self.tag(),
                    summarize_in(ev, &self.channel_id, Some(&requested))
                )),
                FollowMode::Milestone => {
                    if let Some(line) = milestone_in(
                        ev,
                        &self.channel_id,
                        &mut self.delegated_at,
                        Some(&requested),
                    ) {
                        out.push(line);
                    }
                }
            }
        }
        Ok(out)
    }
}

pub(super) fn log_len(store: &ChannelStore, id: &str) -> u64 {
    store
        .events_path(id)
        .ok()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0)
}

/// The `hitl_id`s this log holds a `HitlRequest` for.
fn requested_ids(evs: &[ChannelEvent]) -> HashSet<String> {
    evs.iter()
        .filter(|e| e.kind == EventKind::HitlRequest)
        .filter_map(|e| e.payload.get("hitl_id")?.as_str().map(str::to_string))
        .collect()
}

/// `summarize_in` without the log: a response the gate ignores is assumed to
/// name an open request. Test-only — every live caller has the log.
#[cfg(test)]
pub fn summarize(ev: &ChannelEvent, channel_id: &str) -> String {
    summarize_in(ev, channel_id, None)
}

/// The transcript text for a followed event: who acted, then a kind-specific
/// body. One line, except for a HITL gate: it shows all of what is asked and
/// the exact approve command — that is the whole point of watching, so it must
/// not be one indirection away.
///
/// `requested` is the ids the log holds a request for. A response the
/// gate ignores reads "still waiting" only when something here waits on it:
/// the runtime records a person's chat-gate decision under the agent's own
/// actor in a channel with no `HitlRequest` (`mur-agent-runtime/src/hitl/store.rs`).
fn summarize_in(
    ev: &ChannelEvent,
    channel_id: &str,
    requested: Option<&HashSet<String>>,
) -> String {
    let who = match &ev.actor {
        ChannelActor::Agent { id } => id.as_str(),
        ChannelActor::Human { .. } => "human",
        ChannelActor::System => "system",
    };
    let body = match ev.kind {
        EventKind::Message | EventKind::Note | EventKind::Delegation | EventKind::Handoff => {
            clip(field(ev, &["text"]).unwrap_or(""))
        }
        EventKind::ToolCall => format!(
            "→ {}{}",
            field(ev, &["tool", "command", "description"]).unwrap_or("tool"),
            step(ev)
        ),
        EventKind::ToolResult => {
            let ok = ev
                .payload
                .get("success")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let code = ev
                .payload
                .get("exit_code")
                .and_then(|v| v.as_i64())
                .unwrap_or(-1);
            let out = field(ev, &["output"]).unwrap_or("");
            let head = out.lines().next().unwrap_or("");
            format!(
                "{} {}exit {code}{}",
                if ok { "✓" } else { "✗" },
                step(ev).trim_start(),
                if head.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", clip(head))
                }
            )
        }
        EventKind::StateChange => format!(
            "state: {} → {}",
            field(ev, &["from"]).unwrap_or("?"),
            field(ev, &["to"]).unwrap_or("?")
        ),
        EventKind::Artifact => format!("artifact: {}", field(ev, &["path", "name"]).unwrap_or("?")),
        EventKind::HitlRequest => match serde_json::from_value::<HitlRequest>(ev.payload.clone()) {
            Ok(r) => {
                let asked = Asked::of(&r);
                let mut text = format!("⏸ approval needed ({}):\n{asked}", inline(&r.tool_name));
                // Any agent can write a request; its id must not add to a command.
                if is_plain_id(&r.hitl_id) {
                    text += &format!("\n!{}", asked.answer_command(channel_id, &r.hitl_id));
                }
                text
            }
            Err(_) => "⏸ approval needed (unreadable request)".to_string(),
        },
        EventKind::HitlResponse => match serde_json::from_value::<HitlResponse>(ev.payload.clone())
        {
            Ok(r)
                if !mur_common::hitl::surface::closes_request(&ev.actor, &r.surface)
                    && requested.is_none_or(|ids| ids.contains(&r.hitl_id)) =>
            {
                format!(
                    "ignored {} ({}): not a decision the gate honours, still waiting",
                    r.hitl_id, r.surface
                )
            }
            Ok(r) if !mur_common::hitl::surface::closes_request(&ev.actor, &r.surface) => format!(
                "recorded {} {} ({}): no request for it in this channel",
                if r.allow { "allow" } else { "deny" },
                r.hitl_id,
                r.surface
            ),
            Ok(r) => format!(
                "{} {} ({})",
                if r.allow { "approved" } else { "denied" },
                r.hitl_id,
                r.surface
            ),
            Err(_) => "approval decision (unreadable)".to_string(),
        },
        EventKind::Ask => format!(
            "? → {}: {}",
            field(ev, &["to"]).unwrap_or("?"),
            clip(field(ev, &["question"]).unwrap_or(""))
        ),
        EventKind::AskReply => format!("↩ {}", clip(field(ev, &["text"]).unwrap_or(""))),
        EventKind::Retract => match serde_json::from_value::<RetractPayload>(ev.payload.clone()) {
            Ok(r) => format!(
                "↶ withdrew #{} ({})",
                r.target_seq,
                match r.reason {
                    RetractReason::Cancelled => "cancelled",
                }
            ),
            Err(_) => "↶ withdrew a message (unreadable)".to_string(),
        },
        EventKind::OwnerKeyEnrolled => "🔑 owner key enrolled".to_string(),
    };
    format!("{who}: {body}")
}

/// First present string field among `keys`.
fn field<'a>(ev: &'a ChannelEvent, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| ev.payload.get(*k).and_then(|v| v.as_str()))
        .filter(|s| !s.is_empty())
}

/// `milestone_in` without the log. Test-only — every live caller has the log.
#[cfg(test)]
pub fn milestone(
    ev: &ChannelEvent,
    channel_id: &str,
    delegated_at: &mut HashMap<String, DateTime<Utc>>,
) -> Option<String> {
    milestone_in(ev, channel_id, delegated_at, None)
}

/// One transcript line for a milestone-worthy event — `None` for everything
/// else. Milestones are the transitions a user acts on or anchors to:
/// delegation (turn start), a member's own completion summary (turn end), run
/// outcomes, loop-guard notes, plus everything `summarize_in` already renders
/// loudly (HITL, tool calls, artifacts). Working-state flips and human goal
/// relays stay off the transcript — the rail carries "now"; the transcript
/// keeps history.
///
/// `requested` is the ids the log holds a request for (see [`summarize_in`]).
fn milestone_in(
    ev: &ChannelEvent,
    channel_id: &str,
    delegated_at: &mut HashMap<String, DateTime<Utc>>,
    requested: Option<&HashSet<String>>,
) -> Option<String> {
    match ev.kind {
        EventKind::Delegation => {
            let target = field(ev, &["target_agent"])?;
            delegated_at.insert(target.to_string(), ev.ts);
            let goal = field(ev, &["goal"])
                .map(|g| format!(" — {}", clip_to(g, MILESTONE_MAX)))
                .unwrap_or_default();
            Some(format!("▸ delegated → {target}{goal}"))
        }
        EventKind::Message => {
            // Only a member's own (signed) reply is a milestone — its first
            // line is the member-authored summary of the turn.
            let ChannelActor::Agent { id } = &ev.actor else {
                return None;
            };
            let text = field(ev, &["text"]).unwrap_or("");
            let first = text
                .lines()
                .map(|l| l.trim_start_matches('#').trim())
                .find(|l| !l.is_empty())
                .unwrap_or("");
            let took = delegated_at
                .remove(id.as_str())
                .map(|t| format!(" ({})", fmt_elapsed(ev.ts.signed_duration_since(t))))
                .unwrap_or_default();
            Some(format!("✓ {id}{took} — {}", clip_to(first, MILESTONE_MAX)))
        }
        // Channel-level transitions: one line per finished run (each loop
        // iteration is one run). `working` flips are rail material, not
        // transcript material.
        EventKind::StateChange => match field(ev, &["to"])? {
            "completed" => Some("✓ run completed".to_string()),
            to @ ("failed" | "canceled" | "rejected") => Some(format!("✗ run {to}")),
            _ => None,
        },
        // Loop-guard notes (budget exhausted, stuck detection, …) are exactly
        // what an operator wants on the record.
        EventKind::Note => Some(format!(
            "· {}",
            clip_to(field(ev, &["text"])?, MILESTONE_MAX)
        )),
        EventKind::HitlRequest
        | EventKind::HitlResponse
        | EventKind::ToolCall
        | EventKind::ToolResult
        | EventKind::Artifact => Some(summarize_in(ev, channel_id, requested)),
        EventKind::Retract => None,
        _ => None,
    }
}

/// `45s`, `2m10s`, `1h3m` — coarse on purpose; these are history lines.
pub(crate) fn fmt_elapsed(d: chrono::Duration) -> String {
    let s = d.num_seconds().max(0);
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{}s", s / 60, s % 60)
    } else {
        format!("{}h{}m", s / 3600, (s % 3600) / 60)
    }
}

fn step(ev: &ChannelEvent) -> String {
    field(ev, &["step_id"])
        .map(|s| format!(" [{s}]"))
        .unwrap_or_default()
}

fn clip(s: &str) -> String {
    clip_to(s, TEXT_MAX)
}

fn clip_to(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max).collect();
    format!("{head}…")
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_channel::ChannelService;
    use mur_common::channel::{ChannelActor, EventKind};
    use tempfile::tempdir;

    fn append(home: &Path, cid: &str, kind: EventKind, payload: serde_json::Value) {
        let svc = ChannelService::open(home).unwrap();
        svc.append(cid, ChannelActor::System, kind, payload, None)
            .unwrap();
    }

    /// The whole contract: history is never replayed, new events surface once,
    /// and a quiet channel yields nothing.
    #[test]
    fn follows_from_head_without_replaying_or_repeating() {
        let home = tempdir().unwrap();
        let svc = ChannelService::open(home.path()).unwrap();
        let ch = svc
            .create_for_agent("rustsmith", mur_channel::service::ChannelOwner::Legacy)
            .unwrap();
        append(
            home.path(),
            &ch.id,
            EventKind::Message,
            serde_json::json!({"text": "before following"}),
        );

        let now = Instant::now();
        let mut f = Follow::start(home.path(), &ch.id, &ch.id[..8], now).unwrap();
        assert!(
            f.drain(home.path(), now).unwrap().is_empty(),
            "history must not replay"
        );

        append(
            home.path(),
            &ch.id,
            EventKind::ToolCall,
            serde_json::json!({"step_id": "s1", "tool": "bash"}),
        );
        let lines = f.drain(home.path(), now).unwrap();
        assert_eq!(lines.len(), 1, "one new event → one line: {lines:?}");
        assert!(
            lines[0].contains("bash") && lines[0].contains("s1"),
            "{lines:?}"
        );
        assert!(
            f.drain(home.path(), now).unwrap().is_empty(),
            "same event must not surface twice"
        );
    }

    /// Retract spec §4.4: a raw follow hides the retract line. The withdrawn
    /// message itself was already printed live and cannot be unprinted.
    #[test]
    fn raw_follow_hides_retract_lines() {
        let home = tempdir().unwrap();
        let svc = ChannelService::open(home.path()).unwrap();
        let ch = svc
            .create_for_agent("rustsmith", mur_channel::service::ChannelOwner::Legacy)
            .unwrap();
        let now = Instant::now();
        let mut f = Follow::start(home.path(), &ch.id, &ch.id[..8], now).unwrap();

        append(
            home.path(),
            &ch.id,
            EventKind::Message,
            serde_json::json!({"text": "first draft"}),
        );
        let target = svc.load_events(&ch.id).unwrap().last().unwrap().seq;
        append(
            home.path(),
            &ch.id,
            EventKind::Retract,
            serde_json::json!({"target_seq": target, "reason": "cancelled"}),
        );
        append(
            home.path(),
            &ch.id,
            EventKind::ToolCall,
            serde_json::json!({"step_id": "s1", "tool": "bash"}),
        );

        let lines = f.drain(home.path(), now).unwrap();
        assert_eq!(lines.len(), 2, "retract must not print: {lines:?}");
        assert!(lines.iter().all(|l| !l.contains("withdrew")), "{lines:?}");
        assert!(
            lines[1].contains("bash"),
            "cursor must pass the retract: {lines:?}"
        );
    }

    /// A gate is only useful if the line tells you how to answer it.
    #[test]
    fn hitl_request_line_carries_the_approve_command() {
        let req = mur_common::hitl::HitlRequest {
            hitl_id: "h7".into(),
            action_hash: "abc".into(),
            tier: mur_common::hitl::RiskTier::Write,
            tool_name: "bash".into(),
            tool_input: serde_json::json!({"command": "rm -rf x"}),
            step_or_call_id: "s2".into(),
            agent_id: "rustsmith".into(),
            timeout_ms: 1000,
            summary: "delete x".into(),
            issued_at: Some(chrono::Utc::now()),
        };
        let ev = ChannelEvent {
            seq: 1,
            ts: chrono::Utc::now(),
            actor: ChannelActor::System,
            kind: EventKind::HitlRequest,
            payload: serde_json::to_value(&req).unwrap(),
            idempotency_key: None,
            sig: None,
            key_version: None,
            prev_hash: None,
        };
        let line = summarize(&ev, "ch1");
        assert!(line.contains("mur channel approve ch1 h7"), "{line}");
    }

    /// A response the gate ignores must not read as a decision (#2660).
    #[test]
    fn hitl_response_line_only_claims_a_decision_the_gate_honours() {
        let line_by = |actor: ChannelActor, surface: &str, allow: bool| {
            let resp = HitlResponse {
                reviewer_verdict: None,
                hitl_id: "h7".into(),
                action_hash: "abc".into(),
                allow,
                reason: String::new(),
                surface: surface.into(),
                issued_at: None,
                label: None,
            };
            let ev = mk(
                1,
                0,
                actor,
                EventKind::HitlResponse,
                serde_json::to_value(&resp).unwrap(),
            );
            summarize(&ev, "ch1")
        };
        let line = |surface: &str, allow: bool| line_by(ChannelActor::System, surface, allow);
        for s in ["reviewer", "shadow", "unknown", ""] {
            let l = line(s, true);
            assert!(
                l.contains("ignored h7") && l.contains("still waiting"),
                "{s:?}: {l}"
            );
            assert!(!l.contains("approved"), "{s:?}: {l}");
        }
        let human = || ChannelActor::Human {
            name: "you".into(),
            key: None,
        };
        assert!(line_by(human(), "cli", true).contains("approved h7"));
        assert!(line("policy", false).contains("denied h7"));
        // a human surface counts only from a Human: the gate rejects System
        assert!(line("cli", true).contains("ignored h7"));
        // `auto` / `policy` not written by the gate itself: still waiting.
        let agent = || ChannelActor::Agent { id: "qa".into() };
        for s in ["auto", "policy"] {
            let l = line_by(agent(), s, true);
            assert!(l.contains("ignored h7"), "{s:?}: {l}");
        }
    }

    /// Consult events render in the raw transcript but are not milestones:
    /// an `AskReply` is not a member's turn summary.
    #[test]
    fn consult_kinds_render_raw_but_not_as_milestones() {
        let mut ev = mk(
            1,
            0,
            ChannelActor::Agent { id: "pm".into() },
            EventKind::Ask,
            serde_json::json!({ "to": "tech-writer", "question": "which file?", "expires_at_ms": 0, "nonce": "n1" }),
        );
        assert_eq!(summarize(&ev, "ch1"), "pm: ? → tech-writer: which file?");
        let mut at = HashMap::new();
        assert!(milestone(&ev, "ch1", &mut at).is_none());
        ev.kind = EventKind::AskReply;
        ev.actor = ChannelActor::Agent {
            id: "tech-writer".into(),
        };
        ev.payload = serde_json::json!({ "nonce": "n1", "text": "README.md" });
        assert_eq!(summarize(&ev, "ch1"), "tech-writer: ↩ README.md");
        assert!(milestone(&ev, "ch1", &mut at).is_none());
    }

    // ── Milestone mode ──────────────────────────────────────────────────────

    /// A retract is never a milestone; `summarize` still renders it for any
    /// caller outside the follow tail.
    #[test]
    fn retract_is_never_a_milestone() {
        let ev = mk(
            5,
            0,
            ChannelActor::Human {
                name: "local".into(),
                key: None,
            },
            EventKind::Retract,
            serde_json::json!({ "target_seq": 4, "reason": "cancelled" }),
        );
        assert_eq!(summarize(&ev, "ch1"), "human: ↶ withdrew #4 (cancelled)");
        assert!(milestone(&ev, "ch1", &mut HashMap::new()).is_none());
    }

    fn mk(
        seq: u64,
        secs: i64,
        actor: ChannelActor,
        kind: EventKind,
        payload: serde_json::Value,
    ) -> ChannelEvent {
        ChannelEvent {
            seq,
            ts: chrono::DateTime::from_timestamp(1_700_000_000 + secs, 0).unwrap(),
            actor,
            kind,
            payload,
            idempotency_key: None,
            sig: None,
            key_version: None,
            prev_hash: None,
        }
    }

    #[test]
    fn milestone_delegation_then_reply_carries_elapsed() {
        let mut at = HashMap::new();
        let d = mk(
            1,
            0,
            ChannelActor::System,
            EventKind::Delegation,
            serde_json::json!({"target_agent": "dr_worker_1", "goal": "survey 2026 agent memory designs"}),
        );
        let line = milestone(&d, "fleet-x", &mut at).unwrap();
        assert!(line.contains("delegated → dr_worker_1"), "got: {line}");
        assert!(line.contains("survey 2026"), "got: {line}");

        let m = mk(
            2,
            130,
            ChannelActor::Agent {
                id: "dr_worker_1".into(),
            },
            EventKind::Message,
            serde_json::json!({"text": "## Summary\n\nAll sources verified — synthesizing."}),
        );
        let line = milestone(&m, "fleet-x", &mut at).unwrap();
        assert_eq!(line, "✓ dr_worker_1 (2m10s) — Summary", "got: {line}");
        assert!(at.is_empty(), "the reply consumes the delegation timestamp");
    }

    #[test]
    fn milestone_skips_noise_and_keeps_outcomes() {
        let mut at = HashMap::new();
        let human = mk(
            1,
            0,
            ChannelActor::Human {
                name: "d".into(),
                key: None,
            },
            EventKind::Message,
            serde_json::json!({"text": "the goal"}),
        );
        assert!(milestone(&human, "c", &mut at).is_none());
        let working = mk(
            2,
            0,
            ChannelActor::System,
            EventKind::StateChange,
            serde_json::json!({"from": "submitted", "to": "working"}),
        );
        assert!(milestone(&working, "c", &mut at).is_none());
        let done = mk(
            3,
            0,
            ChannelActor::System,
            EventKind::StateChange,
            serde_json::json!({"from": "working", "to": "completed"}),
        );
        assert_eq!(milestone(&done, "c", &mut at).unwrap(), "✓ run completed");
        let failed = mk(
            4,
            0,
            ChannelActor::System,
            EventKind::StateChange,
            serde_json::json!({"from": "working", "to": "failed"}),
        );
        assert_eq!(milestone(&failed, "c", &mut at).unwrap(), "✗ run failed");
        let note = mk(
            5,
            0,
            ChannelActor::System,
            EventKind::Note,
            serde_json::json!({"text": "budget exhausted"}),
        );
        assert_eq!(
            milestone(&note, "c", &mut at).unwrap(),
            "· budget exhausted"
        );
    }

    #[test]
    fn fmt_elapsed_buckets() {
        use chrono::Duration as D;
        assert_eq!(fmt_elapsed(D::seconds(45)), "45s");
        assert_eq!(fmt_elapsed(D::seconds(130)), "2m10s");
        assert_eq!(fmt_elapsed(D::seconds(3780)), "1h3m");
        assert_eq!(fmt_elapsed(D::seconds(-5)), "0s");
    }

    /// `start_auto` on a channel that does not exist yet must arm quietly and
    /// then surface milestone lines once the run's first events land.
    #[test]
    fn start_auto_tolerates_missing_channel_and_drains_milestones() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let now = Instant::now();
        let mut f = Follow::start_auto(home, "fleet-x", "#fleet-x", now);
        assert!(f.auto);
        append(
            home,
            "fleet-x",
            EventKind::Delegation,
            serde_json::json!({"target_agent": "qa", "goal": "fix tests"}),
        );
        let lines = f.drain(home, now).unwrap();
        assert_eq!(lines, vec!["▸ delegated → qa — fix tests".to_string()]);
    }
}
