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
use super::notify::{call_label, notify_about};
use super::persist::ChannelMeta;
use super::stream::StreamMsg;
use crate::a2a_dial::{DialMode, dial_method};

/// The marker a channel row carries while a backgrounded turn in it waits on
/// a human (spec: "the channel list marker").
pub(super) const WAITING_MARKER: &str = "🔔";
/// The marker a channel row carries while a backgrounded turn in it runs.
pub(super) const RUNNING_MARKER: &str = "⋯";
/// At most this many turns run in the background at once (spec §6). Past it
/// `/bg`, `/new` and a channel switch refuse rather than cancel the turn.
pub(super) const MAX_BG_TURNS: usize = 8;

/// A background turn's state, in the `mur_job_status` vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BgState {
    Running,
    /// An approval is parked, waiting on a human.
    Blocked,
    Done,
    Failed,
    /// Stopped by a human (the task was cancelled).
    Stopped,
    /// The stream to the runtime was lost before the turn said how it ended.
    /// Not a verdict: the turn may still be running, and its reply may still
    /// land in the channel (`mur_job_status`'s `abandoned`, #2748 review).
    Abandoned,
}

impl BgState {
    pub fn word(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Abandoned => "abandoned",
        }
    }
}

/// A background turn that ended while its channel was not on screen. Kept
/// for `/jobs` until that channel is opened; the reply itself is in the
/// channel log.
#[derive(Debug, Clone)]
pub(super) struct Ended {
    pub channel_id: String,
    pub state: BgState,
    pub took_ms: u64,
}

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

/// Why a turn's stream ended without a reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stop {
    pub cause: String,
    /// The task was cancelled, not failed: its marker and end state differ.
    pub cancelled: bool,
}

impl Stop {
    pub fn failed(cause: impl Into<String>) -> Self {
        Self {
            cause: cause.into(),
            cancelled: false,
        }
    }

    /// A finished task's stop, read from its state: `None` = it completed.
    pub fn of_task(task: &Value) -> Option<Self> {
        let cancelled = task.get("state").and_then(Value::as_str) == Some("cancelled");
        super::stream::task_outcome(task)
            .err()
            .map(|cause| Self { cause, cancelled })
    }

    /// The reply slot the runtime fills for this end, byte for byte: under
    /// the shared key the second write is a no-op, and the next turn only
    /// confirms the reply when it matches the runtime's own.
    fn marker(&self) -> String {
        if self.cancelled {
            mur_common::channel::cancelled_turn_marker()
        } else {
            mur_common::channel::failed_turn_marker(&self.cause)
        }
    }
}

/// A completed turn's reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Reply {
    pub text: String,
    /// The model declined the turn after part of this text was shown.
    pub declined: bool,
}

/// How a turn's stream ended: its reply, or why it did not complete.
pub(super) type End = Result<Reply, Stop>;

/// One turn this murmur moved to the background.
#[derive(Debug, Clone)]
pub(super) struct BgTurn {
    pub task_id: String,
    /// The conversation it belongs to, which is not the one in front.
    pub channel: ChannelMeta,
    pub started: Instant,
    pub owner: Owner,
    /// The stream ended before `turn/background` answered; settled when it
    /// does. `true` = the stream was lost rather than ended.
    pub ended: Option<(End, bool)>,
    /// The event the turn answers, for a reply murmur has to write.
    pub reply_to_seq: Option<u64>,
}

/// This session's backgrounded turns. A view, not state: the runtime owns
/// the turn and the channel holds its reply.
#[derive(Debug, Default)]
pub(super) struct BgTurns {
    turns: Vec<BgTurn>,
    ended: Vec<Ended>,
    reload_after_front: Option<String>,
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
        self.turns.iter().any(|t| t.channel.id == channel_id)
    }
    /// Turns whose reply only this murmur can save (or may have to, until
    /// `turn/background` answers): quitting loses it.
    pub fn held_here(&self) -> usize {
        self.turns
            .iter()
            .filter(|t| t.owner != Owner::Runtime)
            .count()
    }
    pub fn ended(&self) -> &[Ended] {
        &self.ended
    }
    /// Remember an unseen end, oldest dropped past `MAX_BG_TURNS`.
    pub fn push_ended(&mut self, e: Ended) {
        self.ended.push(e);
        if self.ended.len() > MAX_BG_TURNS {
            self.ended.remove(0);
        }
    }
    /// The user opened `channel_id`: its ended turns have been seen.
    pub fn forget_ended(&mut self, channel_id: &str) {
        self.ended.retain(|e| e.channel_id != channel_id);
    }
    /// A background reply landed in the open channel while a turn ran in
    /// front: reload the pane once that turn ends.
    pub fn defer_reload(&mut self, channel_id: &str) {
        self.reload_after_front = Some(channel_id.to_string());
    }
    pub fn take_deferred_reload(&mut self) -> Option<String> {
        self.reload_after_front.take()
    }
}

/// Ask the runtime to own `task_id`: park its approvals, write its reply.
/// `Ok(false)` = it parks the approvals but will not write the reply (a
/// runtime from before it did, or one without a channel signer).
pub async fn background_task(
    home: PathBuf,
    agent: String,
    task_id: String,
) -> anyhow::Result<bool> {
    let answer = tokio::task::spawn_blocking(move || {
        dial_method(
            &home,
            &agent,
            "turn/background",
            json!({ "task_id": task_id, "background": true }),
            DialMode::RequireRunning,
        )
    })
    .await??;
    Ok(runtime_writes_reply(&answer))
}

/// Whether a `turn/background` answer promises the runtime writes the
/// reply. Absent = a runtime that predates the promise: it does not.
pub(super) fn runtime_writes_reply(answer: &Value) -> bool {
    answer
        .get(mur_common::channel::TURN_BACKGROUND_WRITES_REPLY_KEY)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// What `/bg`, `/new` and a switch say when the background is full.
fn full_note() -> String {
    format!(
        "{MAX_BG_TURNS} turns already in the background — wait for one to finish, \
         or Esc Esc stops this one; nothing changed"
    )
}

/// `/new` and a channel switch would background the running turn: when the
/// background is full, say so and keep everything as it is (never cancel the
/// turn instead). `true` = refused, the caller stops.
pub(super) fn refuse_when_full(app: &mut App) -> bool {
    if can_background(app) && app.bg_turns.len() >= MAX_BG_TURNS {
        app.push_system(full_note());
        return true;
    }
    false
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
    let Some(channel) = app.channel.clone() else {
        // A turn always persists its user line first, so this is a turn
        // whose append failed; the runtime has nowhere to write the reply.
        return Err("this turn has no channel to finish in — Esc Esc cancels it".into());
    };
    if app.bg_turns.len() >= MAX_BG_TURNS {
        return Err(full_note());
    }
    let reply_to_seq = app.answered_seq();
    app.bg_turns.insert(BgTurn {
        task_id: task_id.clone(),
        channel,
        started: app.turn_started.unwrap_or_else(Instant::now),
        owner: Owner::Pending,
        ended: None,
        reply_to_seq,
    });
    // An approval this turn already raised moves with it: it parks in the
    // runtime and is answered with `/approve` or `mur agent hitl`.
    if app.hitl.as_ref().is_some_and(|_| {
        app.hitl_origin == crate::cmd::fleet::review::murmur::bridge::HitlOrigin::Own
    }) {
        app.hitl = None;
    }
    // The calls queued behind that one were never looked at: auto-approval
    // takes the ones it covers now, or nobody would (their event is spent).
    let (moved, kept) = std::mem::take(&mut app.hitl_queue)
        .into_iter()
        .partition(|(t, _)| t == &task_id);
    app.hitl_queue = kept;
    for (_, req) in &moved {
        super::bg_approve::auto_answer(app, req, tx);
    }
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

/// `turn/background` answered. A refusal, or a runtime that does not write
/// background replies, hands the reply back to murmur; if the stream already
/// ended, settle it now. A runtime refusal is final (it will not write), but a
/// transport error may hide a success, so murmur's write is keyed the same as
/// the runtime's and the second of the two is a no-op.
pub(super) fn on_bg_result(app: &mut App, task_id: &str, result: Result<bool, String>) {
    let Some(t) = app.bg_turns.get_mut(task_id) else {
        return;
    };
    t.owner = match &result {
        Ok(true) => Owner::Runtime,
        Ok(false) | Err(_) => Owner::Murmur,
    };
    let ended = t.ended.take();
    if ended.is_none() {
        match &result {
            Ok(true) => {}
            Ok(false) => {
                let agent = app.agent.clone();
                app.push_system(format!(
                    "this agent's runtime will not save this background reply itself \
                     (it is older than this murmur, or the turn has no channel signer) — \
                     keep murmur open until the turn ends, or `mur agent restart {agent}` \
                     before backgrounding the next one"
                ));
            }
            // #2748 review: the move itself failed, so murmur keeps the write.
            Err(e) => app.push_system(format!(
                "could not hand this background turn to the runtime ({e}) — \
                 keep murmur open until it ends, or its reply is not saved"
            )),
        }
    }
    if let Some((end, lost)) = ended {
        settle(app, task_id, end, lost);
    }
}

/// A backgrounded turn's stream ended (`lost` = the stream dropped before
/// the turn said how it ended). `true` = it was one of ours and is handled;
/// `false` = not a background turn, the caller drops or handles it.
pub(super) fn on_stream_end(app: &mut App, task_id: &str, end: End, lost: bool) -> bool {
    let Some(t) = app.bg_turns.get_mut(task_id) else {
        return false;
    };
    if t.owner == Owner::Pending {
        t.ended = Some((end, lost));
        return true;
    }
    settle(app, task_id, end, lost);
    true
}

/// The reply is in the channel (written by the runtime, or here when the
/// runtime refused the turn): say so, and show it if that channel is open.
fn settle(app: &mut App, task_id: &str, end: End, lost: bool) {
    let Some(t) = app.bg_turns.remove(task_id) else {
        return;
    };
    let handle = super::persist::handle_for(&app.home, &t.channel.id);
    if t.owner == Owner::Murmur {
        let (text, stamp, idem) = murmur_write(task_id, &end, lost);
        let extras = super::persist::AppendExtras {
            task_id: Some(task_id),
            idem: Some(idem),
            background: Some(stamp),
            // A lost stream is not the turn's end: its real reply may still
            // come, and must find the ledger.
            reply_to_seq: if lost { None } else { t.reply_to_seq },
            declined: !lost && end.as_ref().is_ok_and(|r| r.declined),
            ..Default::default()
        };
        let written = super::persist::Session::open_existing(&app.home, &app.agent, &t.channel.id)
            .and_then(|mut s| s.append_keyed("agent", &text, extras));
        if let Err(e) = written {
            app.push_system(format!("background reply for {handle} not saved: {e:#}"));
        }
    }
    let what = match &end {
        Ok(_) => "finished".to_string(),
        Err(e) => format!("ended: {}", e.cause),
    };
    let here = app.channel.as_ref().is_some_and(|c| c.id == t.channel.id);
    // Reload only an idle pane: a turn running in front owns the transcript.
    if here && !app.streaming {
        if let Err(e) = app.switch_channel(&t.channel.id) {
            app.push_system(format!("could not reload {handle}: {e:#}"));
        }
        app.push_system(format!("background turn {what}"));
    } else if here {
        // #2748 review: the turn in front owns the pane; show the reply
        // when it ends instead of pointing at the channel already open.
        app.bg_turns.defer_reload(&t.channel.id);
        app.push_system(format!(
            "background turn {what} — its reply shows when this turn ends"
        ));
    } else {
        let state = match (&end, lost) {
            (_, true) => BgState::Abandoned,
            (Ok(_), false) => BgState::Done,
            (Err(e), false) if e.cancelled => BgState::Stopped,
            (Err(_), false) => BgState::Failed,
        };
        let took_ms = u64::try_from(t.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        app.bg_turns.push_ended(Ended {
            channel_id: t.channel.id.clone(),
            state,
            took_ms,
        });
        app.push_system(format!(
            "background turn in {handle} {what} — /channels {handle} to read it"
        ));
    }
    notify_about(app, Some(&t.channel), &format!("Background turn {what}"));
}

/// What murmur writes for a backgrounded turn it owns: `(text, stamp, key)`.
///
/// A turn murmur saw end is written under the runtime's own key, in the
/// runtime's own shape: when `turn/background` succeeded but its answer was
/// lost, the runtime writes the same reply too, and whichever lands second is
/// a no-op. A `lost` stream says nothing about the turn — it may still be
/// running, owned by the runtime — so its note takes a key of its own and
/// never shadows the reply the runtime may yet write (#2748 review).
fn murmur_write(
    task_id: &str,
    end: &End,
    lost: bool,
) -> (String, mur_common::channel::BackgroundEnd, String) {
    use mur_common::channel::{
        BackgroundEnd, background_lost_idempotency_key, background_reply_idempotency_key,
        stream_lost_marker,
    };
    if lost {
        let cause = match end {
            Ok(_) => "the stream ended without the turn's result",
            Err(stop) => stop.cause.as_str(),
        };
        return (
            stream_lost_marker(cause),
            BackgroundEnd::Abandoned,
            background_lost_idempotency_key(task_id),
        );
    }
    let (text, stamp) = match end {
        Ok(reply) => (super::settlement::split(&reply.text).0, BackgroundEnd::Done),
        Err(stop) if stop.cancelled => (stop.marker(), BackgroundEnd::Stopped),
        Err(stop) => (stop.marker(), BackgroundEnd::Failed),
    };
    (text, stamp, background_reply_idempotency_key(task_id))
}

/// The turn in front ended: show a background reply that landed meanwhile in
/// the channel still open. Call only once `app.streaming` is false.
pub(super) fn after_front_turn(app: &mut App) {
    let Some(channel_id) = app.bg_turns.take_deferred_reload() else {
        return;
    };
    if app.channel.as_ref().is_none_or(|c| c.id != channel_id) {
        return;
    }
    if let Err(e) = app.switch_channel(&channel_id) {
        let handle = super::persist::handle_for(&app.home, &channel_id);
        app.push_system(format!("could not reload {handle}: {e:#}"));
    }
}

/// The approval a backgrounded turn raised. What the session auto-approves in
/// front it auto-approves here too. Anything else is never shown as a modal
/// over the conversation in front — it belongs to another one — but said once,
/// with where to answer it. `true` = handled.
pub(super) fn on_hitl(
    app: &mut App,
    task_id: &str,
    req: &super::stream::HitlRequest,
    tx: &mpsc::Sender<StreamMsg>,
) -> bool {
    let Some(t) = app.bg_turns.iter().find(|t| t.task_id == task_id).cloned() else {
        return false;
    };
    if super::bg_approve::auto_answer(app, req, tx) {
        return true;
    }
    let tool = &req.tool_name;
    let handle = super::persist::handle_for(&app.home, &t.channel.id);
    app.push_system(format!(
        "{WAITING_MARKER} background turn in {handle} wants approval for `{tool}` — \
         /channels {handle}, then /approve or /deny"
    ));
    let message = format!("Approval needed: {}", call_label(req));
    notify_about(app, Some(&t.channel), &message);
    true
}

/// The calls the runtime is holding for a human, by channel id.
#[derive(Debug, Default, Clone)]
pub(crate) struct Parked {
    pub calls: Vec<ParkedCall>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ParkedCall {
    pub hitl_id: String,
    pub tool_name: String,
    pub label: String,
    /// What the call types into a terminal, or opens (`card::detail`).
    pub detail: Option<String>,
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
                        // Shown next to commands to type: see `hitl_pending::parse`.
                        use mur_common::hitl::shown::{inline, is_plain_id};
                        let id = c.get("hitl_id")?.as_str()?;
                        Some(ParkedCall {
                            hitl_id: is_plain_id(id).then(|| id.to_string())?,
                            tool_name: inline(c.get("tool_name")?.as_str()?),
                            label: inline(c.get("label").and_then(Value::as_str).unwrap_or("")),
                            detail: c
                                .get("detail")
                                .and_then(Value::as_str)
                                .map(crate::cmd::agent::hitl_pending::plain_detail),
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

/// The parked calls, off the UI thread. Empty when the agent is not running
/// (nothing can be parked then).
pub(super) async fn parked_now(app: &App) -> Parked {
    let (h, a) = (app.home.clone(), app.agent.clone());
    tokio::task::spawn_blocking(move || fetch_parked(&h, &a))
        .await
        .unwrap_or_default()
}

/// `/jobs` lines for this session's background turns, one each: the live
/// ones (`blocked` when an approval of theirs is parked), then the ones that
/// ended while their channel was not on screen.
pub(super) fn list_lines(app: &App, parked: &Parked, now: Instant) -> Vec<String> {
    let handle = |id: &str| super::persist::handle_for(&app.home, id);
    let live = app.bg_turns.iter().map(|t| {
        let state = if parked.in_channel(&t.channel.id).next().is_some() {
            BgState::Blocked
        } else {
            BgState::Running
        };
        let ms = now.saturating_duration_since(t.started).as_millis();
        let age = super::call_summary::fmt_duration(u64::try_from(ms).unwrap_or(u64::MAX));
        format!("turn {} {} {age}", handle(&t.channel.id), state.word())
    });
    let ended = app.bg_turns.ended().iter().map(|e| {
        let h = handle(&e.channel_id);
        let took = super::call_summary::fmt_duration(e.took_ms);
        format!(
            "turn {h} {} after {took} — /channels {h} to read",
            e.state.word()
        )
    });
    live.chain(ended).collect()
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

/// After switching to `channel_id`: name every approval parked there and the
/// command that answers it. murmur does not rebuild the approval modal for a
/// parked call (the original prompt went to the connection that started the
/// turn); `/approve` / `/deny` answer it through the same authority.
pub(super) fn announce_parked(app: &mut App, parked: &Parked, channel_id: &str) {
    let width = super::bg_approve::short_ids(parked);
    let lines = super::bg_approve::answer_lines(parked.in_channel(channel_id), width);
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
