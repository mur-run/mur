//! `--fleet` status rail: folds a fleet's shared channel into per-member state.

use std::collections::HashSet;
use std::path::Path;
use std::time::Instant;

use chrono::{DateTime, Utc};
use mur_common::channel::{ChannelActor, ChannelEvent, EventKind};
use mur_common::fleet::{Job, JobStatus};

use super::follow::POLL_INTERVAL;

/// Most member rows shown when the rail expands. Blocked sorts first, so
/// whatever is truncated is the least urgent.
pub const MAX_EXPANDED_ROWS: usize = 6;

/// Name of the runtime's built-in delegated-fleet tool. A `StepStarted`
/// carrying this name (with a `fleet` arg) is the TUI's cue to auto-arm the
/// rail and the milestone follow.
pub const FLEET_RUN_TOOL: &str = "fleet_run";

#[derive(Debug, Clone, PartialEq)]
pub enum MemberState {
    /// Waiting on a human. `hitl_id` is what `mur channel approve` takes.
    Blocked {
        summary: String,
        hitl_id: String,
    },
    /// `tool` is the latest ToolCall's command; `since` is when the member
    /// last changed state, rendered as elapsed time so a dead runtime shows
    /// up as a growing number instead of a state we invented.
    Working {
        tool: Option<String>,
        since: DateTime<Utc>,
    },
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MemberRow {
    pub agent: String,
    pub state: MemberState,
}

impl MemberState {
    /// The state's glyph. Lives here rather than in the renderer so the band
    /// and the transcript summary can't drift into two different alphabets.
    pub fn glyph(&self) -> &'static str {
        match self {
            MemberState::Blocked { .. } => "▲",
            MemberState::Working { .. } => "⏵",
            MemberState::Done => "✔",
            MemberState::Failed => "✖",
        }
    }

    /// Sort key: blocked first, then working, then finished.
    fn rank(&self) -> u8 {
        match self {
            MemberState::Blocked { .. } => 0,
            MemberState::Working { .. } => 1,
            MemberState::Done | MemberState::Failed => 2,
        }
    }
}

/// First non-empty string field among `keys`.
fn field<'a>(ev: &'a ChannelEvent, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| ev.payload.get(*k).and_then(|v| v.as_str()))
        .filter(|s| !s.is_empty())
}

/// Fold a channel's events into one row per agent that has acted.
///
/// Only `ChannelActor::Agent` becomes a row: `Human` events are the user's own
/// turns and `System` events are the executor's bookkeeping. A member with no
/// events is absent rather than "idle" — silence is not a state we can read.
pub fn fold_members(events: &[ChannelEvent]) -> Vec<MemberRow> {
    // Insertion-ordered so the sort below is the only thing that reorders.
    let mut rows: Vec<MemberRow> = Vec::new();
    let index = |rows: &mut Vec<MemberRow>, id: &str, ts: DateTime<Utc>| -> usize {
        if let Some(i) = rows.iter().position(|r| r.agent == id) {
            return i;
        }
        rows.push(MemberRow {
            agent: id.to_string(),
            state: MemberState::Working {
                tool: None,
                since: ts,
            },
        });
        rows.len() - 1
    };

    for ev in events {
        // A HitlResponse is written by whoever approved — usually the human —
        // so it is matched by hitl_id across ALL rows, not by actor.
        if ev.kind == EventKind::HitlResponse
            && let Some(id) = field(ev, &["hitl_id"])
        {
            // A response the gate ignores (reviewer / shadow / unknown, or
            // auto / policy not written by the gate) leaves the member
            // blocked, as the gate itself stays waiting.
            if !mur_common::hitl::surface::closes_request(
                &ev.actor,
                field(ev, &["surface"]).unwrap_or(""),
            ) {
                continue;
            }
            for row in rows.iter_mut() {
                if let MemberState::Blocked { hitl_id, .. } = &row.state
                    && hitl_id == id
                {
                    row.state = MemberState::Working {
                        tool: None,
                        since: ev.ts,
                    };
                }
            }
            continue;
        }

        // Production delegate-path shape (v3d-2): the router records each
        // delegation as a System event carrying `target_agent` — the member's
        // turn START. The member itself only ever writes its signed reply
        // Message (turn END). Fold both, so the rail works against real
        // channels and not just the members-emit-their-own-state shape
        // handled below (kept for A2 forward-compatibility).
        if ev.kind == EventKind::Delegation
            && let Some(target) = field(ev, &["target_agent"])
        {
            let target = target.to_string();
            let i = index(&mut rows, &target, ev.ts);
            rows[i].state = MemberState::Working {
                tool: field(ev, &["goal"]).map(str::to_string),
                since: ev.ts,
            };
            continue;
        }

        let ChannelActor::Agent { id } = &ev.actor else {
            continue;
        };

        match ev.kind {
            EventKind::StateChange => {
                let Some(to) = field(ev, &["to"]) else {
                    continue;
                };
                let state = match to {
                    // ChannelState serializes kebab-case (see channel.rs tests).
                    "working" | "submitted" => MemberState::Working {
                        tool: None,
                        since: ev.ts,
                    },
                    "input-required" => MemberState::Blocked {
                        summary: "waiting for input".to_string(),
                        hitl_id: String::new(),
                    },
                    "completed" => MemberState::Done,
                    "failed" | "canceled" | "rejected" => MemberState::Failed,
                    _ => continue,
                };
                let i = index(&mut rows, id, ev.ts);
                rows[i].state = state;
            }
            EventKind::ToolCall => {
                let tool = field(ev, &["command", "tool", "description"]).map(str::to_string);
                let i = index(&mut rows, id, ev.ts);
                // A tool call only annotates a running member; it must not
                // resurrect one that already finished or unblock one waiting.
                if let MemberState::Working { since, .. } = rows[i].state {
                    rows[i].state = MemberState::Working { tool, since };
                }
            }
            EventKind::HitlRequest => {
                let i = index(&mut rows, id, ev.ts);
                rows[i].state = MemberState::Blocked {
                    summary: field(ev, &["summary", "tool_name"])
                        .unwrap_or("approval needed")
                        .to_string(),
                    hitl_id: field(ev, &["hitl_id"]).unwrap_or_default().to_string(),
                };
            }
            EventKind::Message => {
                // The member's signed reply — its turn is over. A Blocked row
                // stays blocked: a HITL gate outlives any message and is only
                // cleared by its HitlResponse above.
                let i = index(&mut rows, id, ev.ts);
                if !matches!(rows[i].state, MemberState::Blocked { .. }) {
                    rows[i].state = MemberState::Done;
                }
            }
            _ => {}
        }
    }

    rows.sort_by(|a, b| {
        a.state
            .rank()
            .cmp(&b.state.rank())
            .then_with(|| a.agent.cmp(&b.agent))
    });
    rows
}

/// Why the last run stopped and the way out, from the System `state-change`
/// the fleet loop writes at its end (`loop_run::emit_stop_event`).
#[derive(Debug, Clone, PartialEq)]
pub struct StopNotice {
    /// The `outcome_label` word: `max-iterations`, `deadline`, `stuck`, …
    pub reason: String,
    pub remedy: Option<String>,
}

/// The most recent stop event, if any. Only System-authored state-changes
/// that carry `stop_reason` count: a member's own state-change is progress,
/// and the DAG's plain `completed` transition is a step ending, not the run.
pub fn fold_stop(events: &[ChannelEvent]) -> Option<StopNotice> {
    events.iter().rev().find_map(|ev| {
        if ev.kind != EventKind::StateChange || ev.actor != ChannelActor::System {
            return None;
        }
        let reason = field(ev, &["stop_reason"])?.to_string();
        Some(StopNotice {
            reason,
            remedy: field(ev, &["remedy"]).map(str::to_string),
        })
    })
}

/// The always-present collapsed line: how far the fleet's work has got.
///
/// `2/5` is jobs in a terminal state over the total — the question a user asks
/// first ("how far along?"), answered by the slow-moving store rather than by
/// the event stream. `run_in_flight` is the TUI's own knowledge that a
/// delegated `fleet_run` step is currently executing: goal-mode runs never
/// touch the job store, so without it an in-flight run reads as "not run yet"
/// (empty store) or as already finished (stale terminal jobs).
///
/// `baseline` is the job ids that already existed the moment THIS dispatch
/// started (see `FleetRail::set_run_in_flight`) — without it, two `fleet_run`
/// calls fired back to back both read the same pre-existing `K ✖ failed` off
/// the queue and a caller reasonably concludes their new job failed when it
/// did not (#1508). `None` when this rail has never attached to a live
/// dispatch (e.g. armed only via `mur fleet status`/`--fleet` before anything
/// ran): there is no "since" boundary yet, so the count stays plain cumulative
/// rather than claiming a split it cannot back up.
pub fn jobs_line(
    fleet: &str,
    jobs: &[Job],
    run_in_flight: bool,
    baseline: Option<&HashSet<String>>,
) -> String {
    if jobs.is_empty() {
        if run_in_flight {
            return format!("fleet · {fleet}   ⏵ run in progress");
        }
        return format!("fleet · {fleet}   not run yet (mur fleet run {fleet})");
    }
    let total = jobs.len();
    let terminal = jobs.iter().filter(|j| j.status.is_terminal()).count();
    let running = jobs
        .iter()
        .filter(|j| j.status == JobStatus::Running)
        .count();
    let is_failed = |j: &Job| matches!(j.status, JobStatus::Failed | JobStatus::Canceled);
    let mut line = format!("fleet · {fleet}   job {terminal}/{total}");
    if running > 0 {
        line.push_str(&format!(" · {running} ⏵ running"));
    }
    match baseline {
        Some(base) => {
            let new_failed = jobs
                .iter()
                .filter(|j| is_failed(j) && !base.contains(&j.id))
                .count();
            let old_failed = jobs
                .iter()
                .filter(|j| is_failed(j) && base.contains(&j.id))
                .count();
            // "this run" first — that is the number the caller who just
            // dispatched actually needs; the pre-existing count is
            // labeled so it can never be mistaken for it.
            if new_failed > 0 {
                line.push_str(&format!(" · {new_failed} ✖ failed (this run)"));
            }
            if old_failed > 0 {
                line.push_str(&format!(
                    " · {old_failed} ✖ failed (queue, before this run)"
                ));
            }
        }
        None => {
            let failed = jobs.iter().filter(|j| is_failed(j)).count();
            if failed > 0 {
                line.push_str(&format!(" · {failed} ✖ failed"));
            }
        }
    }
    if run_in_flight && running == 0 {
        line.push_str(" · ⏵ run in progress");
    }
    line
}

/// What the band renders. Recomputed only when the channel log or the job
/// store actually changed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RailView {
    pub jobs_line: String,
    pub members: Vec<MemberRow>,
    /// Degraded-state text (unreadable channel, unreadable jobs). Rendered in
    /// place of detail; never an error the caller has to handle.
    pub notice: Option<String>,
    /// The last run's stop, rendered under the headline. `None` while a run is
    /// in flight or before the first run.
    pub stop: Option<StopNotice>,
}

impl RailView {
    /// The view as plain transcript lines.
    ///
    /// The band is live state repainted every frame — it is never flushed to
    /// scrollback, so whatever it showed at the end of a run disappears with
    /// the session. This is how the final member states get committed to
    /// history instead. `Working` is spelled "still working" because at run
    /// end that is news, not progress.
    pub fn summary(&self) -> Vec<String> {
        let head = match &self.notice {
            Some(n) => format!("{}  {n}", self.jobs_line),
            None => self.jobs_line.clone(),
        };
        let mut out = vec![head];
        // "finished" is reserved for a converged run; every other stop is
        // announced with its reason and remedy, because the headline alone
        // reads as "done" for a run that hit a cap.
        if let Some(s) = &self.stop
            && s.reason != "converged"
        {
            out.push(match &s.remedy {
                Some(r) => format!("  ■ stopped: {} — {r}", s.reason),
                None => format!("  ■ stopped: {}", s.reason),
            });
        }
        out.extend(self.members.iter().map(|m| {
            let state = match &m.state {
                MemberState::Blocked { summary, .. } => format!("blocked: {summary}"),
                MemberState::Working { tool: Some(t), .. } => format!("still working · {t}"),
                MemberState::Working { tool: None, .. } => "still working".to_string(),
                MemberState::Done => "done".to_string(),
                MemberState::Failed => "failed".to_string(),
            };
            format!("  {} {} · {state}", m.state.glyph(), m.agent)
        }));
        out
    }
}

/// Polls one fleet's channel and job store, folding both into a `RailView`.
///
/// Deliberately a separate type from `Follow`: that one turns events into
/// transcript lines (history, reaches scrollback), this one folds them into
/// current state (repainted every frame, never flushed). Keeping them apart also
/// leaves `app.follow` free, so `/channels <id> --follow` still works while a
/// rail is up.
pub struct FleetRail {
    fleet: String,
    channel_id: String,
    /// Channel log size at the last poll; unchanged size means nothing to parse.
    last_len: u64,
    /// (entry count, newest mtime) seen in the jobs dir at the last poll. The
    /// count catches a deletion that `max(mtime)` alone would miss — removing
    /// any job that isn't the newest leaves the max unchanged and the gate
    /// blind to a real change.
    last_jobs_gate: (usize, Option<std::time::SystemTime>),
    /// A delegated `fleet_run` step is currently executing in this pane
    /// (armed on `StepStarted`, cleared on `StepCompleted`).
    run_in_flight: bool,
    /// Job ids that already existed the moment the CURRENT delegated
    /// dispatch was armed (see `arm_baseline`). `jobs_line` uses this to
    /// split "failed because of the run just fired" from "was already
    /// failed in the queue" (#1508) — without it, two `fleet_run` calls back
    /// to back both report the same pre-existing failure count and a caller
    /// reasonably concludes their new job failed when it did not. `None`
    /// until the first delegated run arms this rail.
    baseline: Option<HashSet<String>>,
    /// True when the rail was auto-armed by a delegated `fleet_run` step
    /// rather than by the user's `--fleet`. An auto-armed rail belongs to one
    /// run and is dropped when that run ends; a `--fleet` rail is a band the
    /// user asked to keep.
    auto: bool,
    view: RailView,
    next_poll: Instant,
}

impl FleetRail {
    pub fn start(fleet: &str) -> Self {
        Self {
            fleet: fleet.to_string(),
            channel_id: format!("fleet-{fleet}"),
            last_len: u64::MAX, // force the first poll to do real work
            last_jobs_gate: (0, None),
            run_in_flight: false,
            baseline: None,
            auto: false,
            view: RailView::default(),
            next_poll: Instant::now(),
        }
    }

    /// A rail armed by a delegated `fleet_run` step (see the `auto` field).
    pub fn start_auto(fleet: &str) -> Self {
        Self {
            auto: true,
            ..Self::start(fleet)
        }
    }

    /// True when this rail belongs to one delegated run, not to `--fleet`.
    pub fn is_auto(&self) -> bool {
        self.auto
    }

    /// The fleet this rail watches.
    pub fn fleet(&self) -> &str {
        &self.fleet
    }

    /// Flip the in-flight flag (see the field doc). Busts the poll gate so the
    /// collapsed line reflects the flip even when nothing on disk moved.
    ///
    /// Flipping ON also snapshots the current job ids as `baseline` (#1508):
    /// this must happen BEFORE the dispatched run's own job can land in the
    /// store, so the snapshot has to be taken here, at arm time, rather than
    /// lazily on the next `poll`. Flipping OFF leaves `baseline` alone — it
    /// is cleared only when a fresh dispatch arms the rail again, so the
    /// split still holds while the rail settles after the run ends.
    pub fn set_run_in_flight(&mut self, home: &Path, v: bool) {
        if self.run_in_flight != v {
            self.run_in_flight = v;
            self.last_len = u64::MAX;
            if v {
                let existing =
                    crate::cmd::fleet::jobs::list_jobs_raw(home, &self.fleet).unwrap_or_default();
                self.baseline = Some(existing.into_iter().map(|j| j.id).collect());
            }
        }
    }

    pub fn view(&self) -> &RailView {
        &self.view
    }

    pub fn next_poll(&self) -> Instant {
        self.next_poll
    }

    /// Recompute if anything moved. Returns true when the view changed, so the
    /// caller redraws only then.
    pub fn poll(&mut self, home: &Path, now: Instant) -> bool {
        self.next_poll = now + POLL_INTERVAL;
        let store = mur_channel::ChannelStore::new(home);
        let len = store
            .events_path(&self.channel_id)
            .ok()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .unwrap_or(0);
        let jobs_gate = jobs_dir_gate(home, &self.fleet);
        if len == self.last_len && jobs_gate == self.last_jobs_gate {
            return false;
        }
        self.last_len = len;
        self.last_jobs_gate = jobs_gate;

        let mut notices: Vec<String> = Vec::new();
        // `load_events` treats a missing log as an empty one (Ok(vec![])) so a
        // brand-new channel with zero events isn't an error — but that means it
        // can't distinguish "this fleet's channel doesn't exist" from "it exists
        // and is quiet". The manifest is the fleet's actual existence check.
        if store.load_manifest(&self.channel_id).is_err() {
            notices.push("⚠ channel unreadable".to_string());
        }
        let events = match store.load_events(&self.channel_id) {
            Ok(evs) => {
                // Same trust rule as every other fold: an event that fails its
                // actor's signature is dropped, never rendered. The rail
                // vouches for OTHER agents, so showing an unverified "done"
                // would lend the UI's credibility to a forgery.
                let require_sig = crate::channel_verify::require_sig_from_env();
                verify_events(home, &self.channel_id, evs, require_sig)
            }
            Err(_) => {
                notices.push("⚠ channel unreadable".to_string());
                Vec::new()
            }
        };

        let members = fold_members(&events);

        // "Load once, use twice" (spec §3): the events already loaded and
        // verified above also feed job reconciliation, the same convergence
        // `mur fleet show`/`mur fleet jobs` apply via `reconcile_jobs` — but
        // applied in memory only (no `save_job`); the rail stays read-only.
        let jobs_line_text = match crate::cmd::fleet::jobs::list_jobs_raw(home, &self.fleet) {
            Ok(mut jobs) => {
                let now_utc = Utc::now();
                let paused_job = crate::cmd::fleet::jobs::paused_job_id(home, &self.fleet);
                // One pass over the channel for every job (only built when a
                // job is running); each job reads only its own run's entry.
                let terminals = jobs
                    .iter()
                    .any(|j| j.status == JobStatus::Running)
                    .then(|| crate::cmd::fleet::jobs::run_terminal_statuses(&events));
                for j in jobs.iter_mut() {
                    if j.status != JobStatus::Running {
                        continue;
                    }
                    let paused = paused_job.as_deref() == Some(j.id.as_str());
                    let channel_terminal = match (&terminals, j.run_id.as_deref()) {
                        (Some(map), Some(run)) if !paused => map.get(run).copied(),
                        _ => None,
                    };
                    if let Some((s, _)) = crate::cmd::fleet::jobs::reconcile_running(
                        j,
                        channel_terminal,
                        now_utc,
                        paused,
                    ) {
                        j.status = s;
                    }
                }
                jobs_line(
                    &self.fleet,
                    &jobs,
                    self.run_in_flight,
                    self.baseline.as_ref(),
                )
            }
            Err(_) => {
                // A corrupt job file must not read as "not run yet" (`jobs_line`
                // on an empty Vec would say exactly that) — fall back to a
                // summary derived from the channel fold instead (spec §4).
                notices.push("⚠ jobs unreadable".to_string());
                channel_derived_line(&self.fleet, &members)
            }
        };

        let view = RailView {
            jobs_line: jobs_line_text,
            members,
            stop: fold_stop(&events),
            notice: if notices.is_empty() {
                None
            } else {
                Some(notices.join("  "))
            },
        };
        let changed = view != self.view;
        self.view = view;
        changed
    }
}

/// Fallback collapsed line when the job store is unreadable (spec §4): counts
/// derived from the channel fold instead of the job store, since the store is
/// exactly what's unavailable.
fn channel_derived_line(fleet: &str, members: &[MemberRow]) -> String {
    let done = members
        .iter()
        .filter(|m| m.state == MemberState::Done)
        .count();
    let working = members
        .iter()
        .filter(|m| matches!(m.state, MemberState::Working { .. }))
        .count();
    let blocked = members
        .iter()
        .filter(|m| matches!(m.state, MemberState::Blocked { .. }))
        .count();
    let failed = members
        .iter()
        .filter(|m| m.state == MemberState::Failed)
        .count();
    let mut line = format!("fleet · {fleet}   member {done}/{} done", members.len());
    if working > 0 {
        line.push_str(&format!(" · {working} ⏵ working"));
    }
    if blocked > 0 {
        line.push_str(&format!(" · {blocked} ▲ blocked"));
    }
    if failed > 0 {
        line.push_str(&format!(" · {failed} ✖ failed"));
    }
    line
}

/// Verify each event against its actor's pubkey, resolving each distinct
/// actor's key ONCE per poll rather than once per event. `actor_pubkey` does
/// up to two file reads plus a rotation-chain verify; on a channel with
/// thousands of events, re-resolving per event means thousands of synchronous
/// file reads on the event-loop thread every ~700ms. Semantics are identical
/// to `channel_verify::verify_event` per event: a signed event whose key can't
/// be resolved fails closed, and only an unsigned one falls back to
/// `!require_sig`.
fn verify_events(
    home: &Path,
    channel_id: &str,
    events: Vec<ChannelEvent>,
    require_sig: bool,
) -> Vec<ChannelEvent> {
    let mut cache: std::collections::HashMap<(String, Option<u32>), Option<[u8; 32]>> =
        std::collections::HashMap::new();
    events
        .into_iter()
        .filter(|ev| {
            let agent = crate::channel_writer::Signer::for_actor(&ev.actor).agent_name();
            // Same key-dir resolution as `actor_pubkey`, including its refusal
            // to join an actor id that is not a valid agent name.
            let pk = *cache
                .entry((agent.to_string(), ev.key_version))
                .or_insert_with(|| {
                    crate::channel_verify::actor_key_dir(home, &ev.actor).and_then(|dir| {
                        mur_channel::sign::resolve_writer_pubkey(&dir, ev.key_version)
                    })
                });
            match pk {
                Some(pk) => mur_channel::sign::verify_one(channel_id, ev, &pk, require_sig),
                None if ev.sig.is_none() => !require_sig,
                None => false,
            }
        })
        .collect()
}

/// (entry count, newest mtime) across the fleet's job files — the cheap "did
/// jobs move?" gate. The count is load-bearing: deleting a non-newest job
/// leaves `max(mtime)` unchanged, so mtime alone misses it.
fn jobs_dir_gate(home: &Path, fleet: &str) -> (usize, Option<std::time::SystemTime>) {
    let dir = crate::cmd::fleet::jobs::jobs_dir(home, fleet);
    let entries: Vec<_> = std::fs::read_dir(dir)
        .map(|rd| rd.flatten().collect())
        .unwrap_or_default();
    let count = entries.len();
    let max_mtime = entries
        .iter()
        .filter_map(|e| e.metadata().ok()?.modified().ok())
        .max();
    (count, max_mtime)
}

#[cfg(test)]
#[path = "fleet_rail/ignored_response_tests.rs"]
mod ignored_response_tests;
#[cfg(test)]
#[path = "fleet_rail/tests.rs"]
mod tests;
