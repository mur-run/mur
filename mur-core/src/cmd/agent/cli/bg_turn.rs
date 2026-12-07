//! Backgrounded agent turns (#2712).
//!
//! `/bg` and `Ctrl+B` move the running agent turn out of the foreground and
//! open a fresh conversation; `/new` and `/channels N` do the same instead of
//! cancelling. The runtime keeps running the turn (it is told with
//! `turn/background`, so an unanswered approval parks instead of timing out);
//! murmur keeps the one thing the runtime cannot — writing the reply into the
//! turn's own channel when it finishes.
//!
//! States use the `mur_job_status` vocabulary. Everything here is murmur's
//! memory of turns it started: nothing is persisted yet beyond the channel
//! events themselves.

use std::time::Instant;

use tokio::sync::mpsc;

use super::persist::Session;
use super::slash_cmds::handle_of;
use super::stream::{self, StreamMsg};
use super::{App, notify_unfocused, settlement};

/// Most turns murmur keeps in the background at once.
pub const MAX_BG_TURNS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BgState {
    Running,
    /// An approval is parked and waiting for a human.
    Blocked,
    Done,
    Failed,
    /// The runtime no longer knows the turn (it restarted) or it was stopped.
    Stopped,
}

impl BgState {
    pub fn word(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }

    /// The marker `/channels` puts in front of the row.
    pub fn marker(self) -> &'static str {
        match self {
            Self::Running => "⏳",
            Self::Blocked => "🔔",
            Self::Done => "✓",
            Self::Failed => "✗",
            Self::Stopped => "■",
        }
    }

    pub fn is_live(self) -> bool {
        matches!(self, Self::Running | Self::Blocked)
    }
}

#[derive(Debug, Clone)]
pub struct BgTurn {
    pub task_id: String,
    pub channel_id: String,
    pub handle: String,
    pub started: Instant,
    pub state: BgState,
    /// Why it ended badly, for the `/jobs` row.
    pub note: Option<String>,
}

#[derive(Debug, Default)]
pub struct BgTurns {
    turns: Vec<BgTurn>,
}

impl BgTurns {
    pub fn iter(&self) -> impl Iterator<Item = &BgTurn> {
        self.turns.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.turns.is_empty()
    }

    /// Turns still running or waiting on an approval.
    pub fn live(&self) -> usize {
        self.turns.iter().filter(|t| t.state.is_live()).count()
    }

    /// Seed a turn without going through `background`, for tests elsewhere
    /// in the CLI that only need one to exist.
    #[cfg(test)]
    pub(crate) fn push_for_test(&mut self, turn: BgTurn) {
        self.turns.push(turn);
    }

    fn get_mut(&mut self, task_id: &str) -> Option<&mut BgTurn> {
        self.turns.iter_mut().find(|t| t.task_id == task_id)
    }

    /// The marker for `channel_id` in `/channels`, if a background turn
    /// belongs to it. A blocked turn outranks a running one.
    pub fn marker(&self, channel_id: &str) -> Option<&'static str> {
        let mut mine = self.turns.iter().filter(|t| t.channel_id == channel_id);
        let first = mine.next()?;
        let best = mine.fold(first.state, |a, t| {
            if t.state == BgState::Blocked || (a != BgState::Blocked && t.state.is_live()) {
                t.state
            } else {
                a
            }
        });
        Some(best.marker())
    }

    /// The user opened `channel_id`: its finished turns have been seen.
    pub fn mark_read(&mut self, channel_id: &str) {
        self.turns
            .retain(|t| t.channel_id != channel_id || t.state.is_live());
    }
}

/// `/jobs` lines for the background turns, one per turn.
pub(super) fn list_lines(app: &App, now: Instant) -> Vec<String> {
    app.bg_turns
        .iter()
        .map(|t| {
            let secs = now.duration_since(t.started).as_secs();
            let note = t
                .note
                .as_deref()
                .map(|n| format!(" — {n}"))
                .unwrap_or_default();
            format!(
                "{} turn #{} {} {secs}s{note}",
                t.state.marker(),
                t.handle,
                t.state.word()
            )
        })
        .collect()
}

/// Put each background turn's marker at the front of its `/channels` row.
/// Rows start `  N · handle · …`; a row with no turn is left byte-for-byte.
pub(super) fn mark_rows(
    turns: &BgTurns,
    conversations: &[super::persist::SessionInfo],
    listing: String,
) -> String {
    if turns.is_empty() {
        return listing;
    }
    listing
        .lines()
        .map(|line| {
            let marked = conversations.iter().find_map(|s| {
                let key = format!(" · {} · ", s.handle);
                line.contains(&key).then(|| turns.marker(&s.id)).flatten()
            });
            match marked {
                Some(m) => format!("{m} {}", line.trim_start()),
                None => line.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `/bg` and `Ctrl+B`: act on whatever is in the foreground. A `!command`
/// first (so with both running the order is fixed), then the agent turn.
pub(super) fn background(app: &mut App, tx: &mpsc::Sender<StreamMsg>) {
    if app.live_shell.is_some() {
        if let Err(note) = super::jobs_cmd::detach_foreground(app) {
            app.push_system(note);
        }
        return;
    }
    if !app.streaming {
        app.push_system("nothing is running in the foreground");
        return;
    }
    match detach_turn(app, tx) {
        Ok(handle) => {
            app.finish_partial();
            match Session::create(&app.home, &app.agent) {
                Ok(s) => app.start_new_session(s),
                Err(e) => app.push_system(format!("could not start new session: {e}")),
            }
            app.push_system(format!(
                "turn #{handle} moved to the background — /channels {handle} to open it, /jobs to list"
            ));
        }
        Err(e) => app.push_system(e.note()),
    }
}

/// What `/new` and `/channels N` do with a running turn: leave it running in
/// the background when that is possible, cancel it when its conversation was
/// never saved (its reply has nowhere to go).
///
/// Returns `false` when the caller must stay put: the background is full, so
/// the turn is neither moved nor cancelled — switching away would drop work
/// the user expects to keep.
#[must_use]
pub(super) fn park_or_cancel(app: &mut App, tx: &mpsc::Sender<StreamMsg>) -> bool {
    if !app.streaming {
        return true;
    }
    match detach_turn(app, tx) {
        Ok(handle) => {
            app.finish_partial();
            app.push_system(format!("turn #{handle} keeps running in the background"));
            true
        }
        Err(Detach::Full(note)) => {
            app.push_system(format!("{note}; this turn stays here"));
            false
        }
        Err(Detach::Unsaved(_) | Detach::Idle(_)) => {
            super::hitl::cancel_in_flight(app, tx);
            true
        }
    }
}

/// Why a turn could not be moved to the background.
enum Detach {
    Idle(String),
    Unsaved(String),
    Full(String),
}

impl Detach {
    fn note(self) -> String {
        match self {
            Self::Idle(n) | Self::Unsaved(n) | Self::Full(n) => n,
        }
    }
}

/// Register the foreground turn as a background one and tell the runtime.
/// Leaves the foreground state alone — the caller resets it.
fn detach_turn(app: &mut App, tx: &mpsc::Sender<StreamMsg>) -> Result<String, Detach> {
    let Some(task_id) = app.current_task_id.clone() else {
        return Err(Detach::Idle("nothing is running in the foreground".into()));
    };
    let Some(ch) = app.channel.clone() else {
        return Err(Detach::Unsaved(
            "this conversation is not saved yet — nowhere to put the reply".into(),
        ));
    };
    if app.bg_turns.live() >= MAX_BG_TURNS {
        return Err(Detach::Full(format!(
            "{MAX_BG_TURNS} turns already in the background — wait for one to finish"
        )));
    }
    let handle = handle_of(ch.ordinal, &ch.handle);
    app.bg_turns.turns.push(BgTurn {
        task_id: task_id.clone(),
        channel_id: ch.id,
        handle: handle.clone(),
        started: app.turn_started.unwrap_or_else(Instant::now),
        state: BgState::Running,
        note: None,
    });
    let (h, a, t) = (app.home.clone(), app.agent.clone(), tx.clone());
    tokio::spawn(async move {
        if let Err(e) = stream::background_turn(h, a, task_id.clone()).await {
            // The turn keeps running either way; only the no-timeout
            // guarantee for its approvals is missing.
            let _ = t
                .send(StreamMsg::Note(format!(
                    "could not park approvals for the background turn: {e:#}"
                )))
                .await;
        }
    });
    Ok(handle)
}

/// Route a stream event that belongs to a background turn. Returns the event
/// back when it is not one, so the foreground handler sees it.
pub(super) fn route(app: &mut App, msg: StreamMsg) -> Option<StreamMsg> {
    // Events with no task id (`Note`, `EgressDenied`, …) are never a
    // background turn's; the foreground shows them.
    let Some(tid) = msg.task_id().map(str::to_string) else {
        return Some(msg);
    };
    if app.bg_turns.get_mut(&tid).is_none() {
        return Some(msg);
    }
    match msg {
        StreamMsg::Hitl { req, .. } => {
            let (handle, id) = {
                let t = app.bg_turns.get_mut(&tid)?;
                t.state = BgState::Blocked;
                (t.handle.clone(), req.hitl_id.clone())
            };
            let label = mur_common::hitl::label::decision_label(&req.tool_name, &req.tool_input);
            app.push_system(format!(
                "🔔 turn #{handle} is waiting for approval: {label}\n  approve: mur agent hitl {a} approve {id}\n  deny:    mur agent hitl {a} deny {id}",
                a = app.agent
            ));
            if !app.focused {
                notify_unfocused(&app.agent, "A background turn needs approval");
            }
        }
        StreamMsg::Delta { .. }
        | StreamMsg::StepStarted { .. }
        | StreamMsg::StepCompleted { .. }
        | StreamMsg::StepTokens { .. } => {
            // Output after an approval means it was answered.
            if let Some(t) = app.bg_turns.get_mut(&tid)
                && t.state == BgState::Blocked
            {
                t.state = BgState::Running;
            }
        }
        StreamMsg::Done { task, .. } => finish(app, &tid, &task),
        StreamMsg::Err { error, .. } => end(app, &tid, BgState::Failed, error),
        StreamMsg::TurnLost { note, .. } => end(app, &tid, BgState::Stopped, note),
        _ => {}
    }
    None
}

fn finish(app: &mut App, tid: &str, task: &serde_json::Value) {
    match stream::task_outcome(task) {
        Ok((reply, reply_task)) => {
            let (text, _) = settlement::split(&reply);
            let Some(t) = app.bg_turns.get_mut(tid) else {
                return;
            };
            let channel = t.channel_id.clone();
            let saved = Session::open_existing(&app.home, &app.agent, &channel)
                .and_then(|mut s| s.append("agent", &text, reply_task.as_deref(), &[]));
            match saved {
                Ok(_) => end(app, tid, BgState::Done, String::new()),
                Err(e) => end(
                    app,
                    tid,
                    BgState::Failed,
                    format!("finished but the reply was not saved: {e}"),
                ),
            }
        }
        Err(cause) => end(app, tid, BgState::Failed, cause),
    }
}

fn end(app: &mut App, tid: &str, state: BgState, note: String) {
    let Some(t) = app.bg_turns.get_mut(tid) else {
        return;
    };
    t.state = state;
    let handle = t.handle.clone();
    if !note.is_empty() {
        t.note = Some(note.clone());
    }
    let line = match state {
        BgState::Done => format!("✓ turn #{handle} finished — /channels {handle} to read it"),
        _ => format!("{} turn #{handle} {}: {note}", state.marker(), state.word()),
    };
    app.push_system(line);
    if !app.focused {
        notify_unfocused(&app.agent, "A background turn ended");
    }
}

/// Quit: a background turn's reply is written by this process, so leaving
/// one running would lose it. Cancel each, best-effort.
pub(super) fn cancel_all(app: &mut App, tx: &mpsc::Sender<StreamMsg>) {
    let ids: Vec<String> = app
        .bg_turns
        .iter()
        .filter(|t| t.state.is_live())
        .map(|t| t.task_id.clone())
        .collect();
    for id in ids {
        let (h, a, t2) = (app.home.clone(), app.agent.clone(), tx.clone());
        let handle = tokio::spawn(async move {
            if let Err(e) = stream::cancel_task(h, a, id).await {
                let _ = t2
                    .send(StreamMsg::Note(format!("cancel failed: {e:#}")))
                    .await;
            }
        });
        app.track_cancel(handle);
    }
}

#[cfg(test)]
mod tests;
