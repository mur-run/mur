//! #2712: moving a running agent turn to the background.
//!
//! `/bg`, `/background` and Ctrl+B act on whatever runs in the foreground: a
//! `!cmd` first (it becomes a job), else the agent turn. `/new` and a channel
//! switch background a running turn instead of cancelling it.
//!
//! A backgrounded turn is the runtime's from then on. murmur sends
//! `turn/background`, which makes its undecided approvals park for a human
//! instead of timing out and makes the runtime write the reply into the
//! turn's channel itself (signed, keyed by task id), so the reply survives
//! murmur quitting. murmur only keeps a small table for this session's
//! status line and the channel-list marker; nothing in it is the source of
//! truth. The channel log is.

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::app::App;
use super::stream::StreamMsg;
use crate::a2a_dial::{DialMode, dial_method};

/// The marker a channel row carries while a backgrounded turn in it waits on
/// a human (spec: "the channel list marker").
pub(super) const WAITING_MARKER: &str = "🔔";
/// The marker a channel row carries while a backgrounded turn in it runs.
pub(super) const RUNNING_MARKER: &str = "⋯";

/// Who writes a backgrounded turn's reply into its channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Owner {
    /// `turn/background` has not answered yet.
    Pending,
    /// The runtime accepted the turn and writes the reply itself.
    Runtime,
    /// The runtime refused (the turn had already ended, or the agent is
    /// gone): the reply still reaches this murmur's stream, and murmur
    /// writes it, exactly as for a foreground turn.
    Murmur,
}

/// How a turn's stream ended: the reply text, or why it failed.
pub(super) type End = Result<String, String>;

/// One turn this murmur moved to the background.
#[derive(Debug, Clone)]
pub(super) struct BgTurn {
    pub task_id: String,
    pub channel_id: String,
    pub started: Instant,
    pub owner: Owner,
    /// The stream ended before `turn/background` answered; settled when it does.
    pub ended: Option<End>,
}

/// This session's backgrounded turns. A view, not state: the runtime owns
/// the turn and the channel holds its reply.
#[derive(Debug, Default)]
pub(super) struct BgTurns {
    turns: Vec<BgTurn>,
}

impl BgTurns {
    pub fn insert(&mut self, t: BgTurn) {
        self.turns.retain(|x| x.task_id != t.task_id);
        self.turns.push(t);
    }
    pub fn remove(&mut self, task_id: &str) -> Option<BgTurn> {
        let i = self.turns.iter().position(|t| t.task_id == task_id)?;
        Some(self.turns.remove(i))
    }
    pub fn get_mut(&mut self, task_id: &str) -> Option<&mut BgTurn> {
        self.turns.iter_mut().find(|t| t.task_id == task_id)
    }
    pub fn contains(&self, task_id: &str) -> bool {
        self.turns.iter().any(|t| t.task_id == task_id)
    }
    pub fn len(&self) -> usize {
        self.turns.len()
    }
    pub fn iter(&self) -> impl Iterator<Item = &BgTurn> {
        self.turns.iter()
    }
    pub fn in_channel(&self, channel_id: &str) -> bool {
        self.turns.iter().any(|t| t.channel_id == channel_id)
    }
}

/// Ask the runtime to own `task_id`: park its approvals, write its reply.
pub async fn background_task(home: PathBuf, agent: String, task_id: String) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || {
        dial_method(
            &home,
            &agent,
            "turn/background",
            json!({ "task_id": task_id, "background": true }),
            DialMode::RequireRunning,
        )
    })
    .await??;
    Ok(())
}

/// Whether a backgroundable agent turn is in the foreground: one that has a
/// task id and a channel the runtime can write its reply to.
pub(super) fn can_background(app: &App) -> bool {
    app.streaming && app.current_task_id.is_some() && app.channel.is_some()
}

/// Move the foreground agent turn to the background. The local view lets go
/// at once; the `turn/background` call runs off the UI thread and only says
/// something when it fails. Returns the task id moved.
///
/// The caller decides what opens in front afterwards (a new conversation,
/// another channel, or nothing for `/new` that will reset anyway).
pub(super) fn detach_turn(app: &mut App, tx: &mpsc::Sender<StreamMsg>) -> Result<String, String> {
    if !app.streaming {
        return Err("no agent turn is running in the foreground".into());
    }
    let Some(task_id) = app.current_task_id.clone() else {
        return Err("no agent turn is running in the foreground".into());
    };
    let Some(channel) = app.channel.as_ref().map(|c| c.id.clone()) else {
        // A turn always persists its user line first, so this is a turn
        // whose append failed; the runtime has nowhere to write the reply.
        return Err("this turn has no channel to finish in — Esc Esc cancels it".into());
    };
    app.bg_turns.insert(BgTurn {
        task_id: task_id.clone(),
        channel_id: channel,
        started: app.turn_started.unwrap_or_else(Instant::now),
        owner: Owner::Pending,
        ended: None,
    });
    // An approval this turn already raised moves with it: it parks in the
    // runtime and is answered from the channel list or `mur agent hitl`.
    if app.hitl.as_ref().is_some_and(|_| {
        app.hitl_origin == crate::cmd::fleet::review::murmur::bridge::HitlOrigin::Own
    }) {
        app.hitl = None;
    }
    app.hitl_queue.retain(|(t, _)| t != &task_id);
    // The transcript is replaced by whatever opens in front next; only the
    // in-flight bookkeeping must let go, so the next input starts a new turn
    // instead of steering this one.
    app.streaming = false;
    app.current_task_id = None;
    app.turn_started = None;
    app.inflight_params = None;
    let (h, a, t, tid) = (
        app.home.clone(),
        app.agent.clone(),
        tx.clone(),
        task_id.clone(),
    );
    tokio::spawn(async move {
        let result = background_task(h, a, tid.clone())
            .await
            .map_err(|e| format!("{e:#}"));
        let _ = t
            .send(StreamMsg::BgResult {
                task_id: tid,
                result,
            })
            .await;
    });
    Ok(task_id)
}

/// `/bg` and Ctrl+B: a `!cmd` first, then the agent turn (fixed order, so a
/// second press does the second thing). A moved turn opens a new
/// conversation in front.
pub(super) fn background_foreground(app: &mut App, tx: &mpsc::Sender<StreamMsg>) {
    if app.live_shell.as_ref().is_some_and(|l| l.detachable) {
        if let Err(note) = super::jobs_cmd::detach_foreground(app) {
            app.push_system(note);
        }
        return;
    }
    if !app.streaming {
        app.push_system(
            "nothing running in the foreground — /bg moves a !command or an agent turn",
        );
        return;
    }
    match detach_turn(app, tx) {
        Ok(_) => {
            let handle = app
                .channel
                .as_ref()
                .map(|c| c.handle.clone())
                .unwrap_or_default();
            open_fresh(app);
            app.push_system(format!(
                "conversation {handle} moved to the background — its reply lands there; /channels shows it"
            ));
        }
        Err(note) => app.push_system(note),
    }
}

/// Open an empty conversation in front, leaving jobs and background turns
/// running. Shared by `/bg` and `/new`.
pub(super) fn open_fresh(app: &mut App) {
    match super::persist::Session::create(&app.home, &app.agent) {
        Ok(s) => app.start_new_session(s),
        Err(e) => app.push_system(format!("could not start new session: {e}")),
    }
}

/// `turn/background` answered. A refusal hands the reply back to murmur;
/// if the stream already ended, settle it now.
pub(super) fn on_bg_result(app: &mut App, task_id: &str, result: Result<(), String>) {
    let Some(t) = app.bg_turns.get_mut(task_id) else {
        return;
    };
    t.owner = match &result {
        Ok(()) => Owner::Runtime,
        Err(_) => Owner::Murmur,
    };
    if let Some(end) = t.ended.take() {
        settle(app, task_id, end);
    }
}

/// A backgrounded turn's stream ended. `true` = it was one of ours and is
/// handled; `false` = not a background turn, the caller drops or handles it.
pub(super) fn on_stream_end(app: &mut App, task_id: &str, end: End) -> bool {
    let Some(t) = app.bg_turns.get_mut(task_id) else {
        return false;
    };
    if t.owner == Owner::Pending {
        t.ended = Some(end);
        return true;
    }
    settle(app, task_id, end);
    true
}

/// The reply is in the channel (written by the runtime, or here when the
/// runtime refused the turn): say so, and show it if that channel is open.
fn settle(app: &mut App, task_id: &str, end: End) {
    let Some(t) = app.bg_turns.remove(task_id) else {
        return;
    };
    let handle = super::persist::handle_for(&app.home, &t.channel_id);
    if t.owner == Owner::Murmur {
        let text = match &end {
            Ok(reply) => super::settlement::split(reply).0,
            Err(cause) => format!("turn ended: {cause}"),
        };
        let written = super::persist::Session::open_existing(&app.home, &app.agent, &t.channel_id)
            .and_then(|mut s| s.append("agent", &text, Some(task_id), &[]));
        if let Err(e) = written {
            app.push_system(format!("background reply for {handle} not saved: {e:#}"));
        }
    }
    let what = match &end {
        Ok(_) => "finished".to_string(),
        Err(e) => format!("ended: {e}"),
    };
    let here = app.channel.as_ref().is_some_and(|c| c.id == t.channel_id);
    // Reload only an idle pane: a turn running in front owns the transcript.
    if here && !app.streaming {
        if let Err(e) = app.switch_channel(&t.channel_id) {
            app.push_system(format!("could not reload {handle}: {e:#}"));
        }
        app.push_system(format!("background turn {what}"));
    } else {
        app.push_system(format!(
            "background turn in {handle} {what} — /channels {handle} to read it"
        ));
    }
    if !app.focused {
        super::notify::notify_unfocused(&app.agent, &format!("Background turn {what}"));
    }
}

/// The approval a backgrounded turn raised. Never shown as a modal over the
/// conversation in front — it belongs to another one — but said once, with
/// where to answer it. `true` = handled.
pub(super) fn on_hitl(app: &mut App, task_id: &str, tool: &str) -> bool {
    let Some(t) = app.bg_turns.iter().find(|t| t.task_id == task_id).cloned() else {
        return false;
    };
    let handle = super::persist::handle_for(&app.home, &t.channel_id);
    app.push_system(format!(
        "{WAITING_MARKER} background turn in {handle} wants approval for `{tool}` — \
         /channels {handle} to answer it there"
    ));
    if !app.focused {
        super::notify::notify_unfocused(&app.agent, &format!("Tool approval needed: {tool}"));
    }
    true
}

/// The calls the runtime is holding for a human, by channel id.
#[derive(Debug, Default, Clone)]
pub(super) struct Parked {
    pub calls: Vec<ParkedCall>,
}

#[derive(Debug, Clone)]
pub(super) struct ParkedCall {
    pub hitl_id: String,
    pub tool_name: String,
    pub label: String,
    pub channel_id: Option<String>,
}

impl Parked {
    pub fn from_value(v: &Value) -> Self {
        let calls = v
            .get("pending")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|c| {
                        Some(ParkedCall {
                            hitl_id: c.get("hitl_id")?.as_str()?.to_string(),
                            tool_name: c.get("tool_name")?.as_str()?.to_string(),
                            label: c
                                .get("label")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            channel_id: c
                                .get("channel_id")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self { calls }
    }

    pub fn in_channel(&self, channel_id: &str) -> impl Iterator<Item = &ParkedCall> {
        self.calls
            .iter()
            .filter(move |c| c.channel_id.as_deref() == Some(channel_id))
    }
}

/// `hitl/pending`, best effort: an agent that is not running parks nothing.
pub(super) fn fetch_parked(home: &Path, agent: &str) -> Parked {
    dial_method(
        home,
        agent,
        "hitl/pending",
        Value::Null,
        DialMode::RequireRunning,
    )
    .map(|v| Parked::from_value(&v))
    .unwrap_or_default()
}

/// The marker a `/channels` row carries: waiting on a human beats running.
pub(super) fn marker_for(app: &App, parked: &Parked, channel_id: &str) -> Option<&'static str> {
    if parked.in_channel(channel_id).next().is_some() {
        Some(WAITING_MARKER)
    } else if app.bg_turns.in_channel(channel_id) {
        Some(RUNNING_MARKER)
    } else {
        None
    }
}

/// After switching to `channel_id`: name every approval parked there and how
/// to answer it. murmur does not rebuild the approval modal for a parked call
/// (the original prompt went to the connection that started the turn); the
/// answer goes through the same authority `mur agent hitl approve` uses.
pub(super) fn announce_parked(app: &mut App, parked: &Parked, channel_id: &str) {
    let agent = app.agent.clone();
    let lines: Vec<String> = parked
        .in_channel(channel_id)
        .map(|c| {
            let short: String = c.hitl_id.chars().take(8).collect();
            let what = if c.label.is_empty() {
                &c.tool_name
            } else {
                &c.label
            };
            format!("  {WAITING_MARKER} {what} — mur agent hitl {agent} approve {short} (or deny)")
        })
        .collect();
    if lines.is_empty() {
        return;
    }
    app.push_system(format!(
        "a background turn here is waiting on you:\n{}",
        lines.join("\n")
    ));
}

/// The status-line note, when anything runs in the background: the count,
/// and how long the oldest has been running.
pub(super) fn status_note(app: &App) -> Option<String> {
    let oldest = app.bg_turns.iter().map(|t| t.started).min()?;
    let ms = u64::try_from(oldest.elapsed().as_millis()).unwrap_or(u64::MAX);
    let age = super::call_summary::fmt_duration(ms);
    Some(match app.bg_turns.len() {
        1 => format!("1 bg turn · {age}"),
        n => format!("{n} bg turns · oldest {age}"),
    })
}

#[cfg(test)]
#[path = "bg_turn_tests.rs"]
mod tests;
