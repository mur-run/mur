//! #2085 option C: approvals a headless caller chose to wait for.
//!
//! `mur agent send --wait-approval` cannot answer a prompt itself, but it can
//! wait while a human answers from another terminal. The turn opens a *window*
//! here; while it is open, the headless gate parks an undecided `Ask` call on
//! the ordinary `hitl_id → oneshot` (so `tool/hitl_respond` and its approval
//! authority are unchanged) and records it as *parked*, which is all
//! `hitl/pending` lists. Nothing here decides anything: an expired window, a
//! closed one, or a restarted runtime all end in the call not running.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::Serialize;

/// How long a backgrounded turn's undecided call waits for a human. Long
/// enough that it never expires while anyone still cares, short enough to
/// stay a valid timer deadline; the approval is still never *decided* by
/// running out (see [`crate::hitl::batch::is_timeout`]).
pub const BACKGROUND_PARK_MAX: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long an attended turn's undecided call waits once the client that
/// started the turn has disconnected without moving it to the background.
/// Nobody chose to leave it waiting, so it gets a day to be answered from
/// `mur agent hitl approve` or the inbox, not a week.
pub const DISCONNECTED_PARK_MAX: Duration = Duration::from_secs(24 * 60 * 60);

/// How many answers [`Parking::note_answer`] keeps. Only a prompt still on
/// some screen needs one, so the oldest are dropped.
const ANSWERS_KEPT: usize = 256;

/// How an approval was answered, for a client that showed the same prompt but
/// was not the one that answered it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Answered {
    pub hitl_id: String,
    pub allow: bool,
}

/// One call waiting on a human. The redacted label, never the tool input, same
/// rule as the decision log (#1806). The one exception is `detail`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ParkedCall {
    pub hitl_id: String,
    pub task_id: String,
    pub tool_name: String,
    pub label: String,
    /// For a call that types into or opens a terminal: its text, masked, and
    /// where it goes (`mur_common::pty_session::card::detail`). The label is
    /// the same for all of them, so without this a person could approve an
    /// `rm` believing it is an `ls`. Only here and in the owner's live
    /// `hitl/pending` reply; never in the decision log or the inbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub parked_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// #2712: the conversation channel of the turn that asked, so a client
    /// can mark that channel as waiting on a human. `None` for a call that
    /// belongs to no channel turn (headless sends, the SSH gate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
}

#[derive(Default)]
struct Inner {
    /// Turn id → until when an undecided call of that turn may wait.
    windows: HashMap<String, Instant>,
    /// `hitl_id` → the call waiting on it.
    calls: HashMap<String, ParkedCall>,
    /// The latest delivered answers, oldest first.
    answered: VecDeque<Answered>,
    /// #2712: attended turns the user moved to the background. Nobody is
    /// watching them, so an undecided call parks instead of timing out.
    background: HashSet<String>,
    /// Woken whenever a turn is moved to the background, so a wait already
    /// in progress can notice and stop counting down.
    background_signal: Arc<tokio::sync::Notify>,
    /// #2712: turns whose reply the runtime writes to the channel itself.
    /// Set on the first move to the background and kept when the turn is
    /// brought back: the client that started it has stopped tracking it, so
    /// handing the write back would lose the reply. Cleared with the turn.
    reply_owned: HashSet<String>,
    /// #2712: turns past the point where the runtime decides who writes the
    /// reply. A move to the background after it is refused, or the reply
    /// would be nobody's: the runtime already passed on it and the client
    /// has stopped tracking the turn.
    settled: HashSet<String>,
    /// #2712: turns that belong to a channel conversation, noted before the
    /// turn can be moved. Only these have a channel to write a reply into;
    /// for any other the client keeps the write. Cleared with the turn.
    with_channel: HashSet<String>,
    /// Turns moved to the background because their client disconnected →
    /// the latest instant any undecided call of theirs may still wait. Also
    /// pulls in a wait that was already parked before the client left.
    disconnected: HashMap<String, Instant>,
    /// Test-only override of [`DISCONNECTED_PARK_MAX`].
    #[cfg(test)]
    disconnect_park_max: Option<Duration>,
    /// #2770: where a batch parked at the ordinary timeout is announced.
    /// `None` = nowhere (tests, or a runtime started without an agent home).
    alert: Option<super::park_alert::ParkAlert>,
    /// Test-only override of [`BACKGROUND_PARK_MAX`], so a test can let a
    /// parked wait run out without waiting a week.
    #[cfg(test)]
    park_max: Option<Duration>,
    /// Test-only probe run right before a timeout park is announced, so a
    /// test can try to land an answer in exactly that spot.
    #[cfg(test)]
    before_announce: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Shared by the runner (which parks) and the `hitl/pending` handler (which
/// lists). Cheap to clone. A std mutex: every critical section is a map
/// operation, never held across an await.
#[derive(Clone, Default)]
pub struct Parking(Arc<Mutex<Inner>>);

impl Inner {
    fn disconnect_park_max(&self) -> Duration {
        #[cfg(test)]
        if let Some(d) = self.disconnect_park_max {
            return d;
        }
        DISCONNECTED_PARK_MAX
    }
}

impl Parking {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A poisoned map is still a valid map; refusing to list or close a
        // window because another thread panicked would only strand a turn.
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Remember that a decision reached the gate waiting on `hitl_id`, and
    /// stop listing the call. The gate unlists it too, but it settles a batch
    /// in order, so a later call answered first would stay listed until every
    /// earlier one is answered. One lock: no reader finds it in neither place.
    pub fn note_answer(&self, hitl_id: &str, allow: bool) {
        let mut g = self.lock();
        g.calls.remove(hitl_id);
        if g.answered.len() >= ANSWERS_KEPT {
            g.answered.pop_front();
        }
        g.answered.push_back(Answered {
            hitl_id: hitl_id.to_string(),
            allow,
        });
    }

    /// The answers still remembered, oldest first.
    pub fn answers(&self) -> Vec<Answered> {
        self.lock().answered.iter().cloned().collect()
    }

    /// Whether `hitl_id` was allowed; `None` = no remembered answer.
    pub fn answer_of(&self, hitl_id: &str) -> Option<bool> {
        let g = self.lock();
        g.answered
            .iter()
            .find(|a| a.hitl_id == hitl_id)
            .map(|a| a.allow)
    }

    /// Let this turn's undecided calls wait up to `wait` from now.
    pub fn open_window(&self, task_id: &str, wait: Duration) {
        self.lock()
            .windows
            .insert(task_id.to_string(), Instant::now() + wait);
    }

    /// Pull the window in to the turn's deadline when that comes first: the
    /// deadline is the outer bound, a parked call must not outlive it.
    pub fn clamp_window(&self, task_id: &str, deadline: Option<Instant>) {
        let Some(d) = deadline else { return };
        if let Some(until) = self.lock().windows.get_mut(task_id)
            && d < *until
        {
            *until = d;
        }
    }

    /// Time left in this turn's window. `None` = no window, or it has passed:
    /// the caller then refuses at once, exactly as without the flag.
    pub fn remaining(&self, task_id: &str) -> Option<Duration> {
        let until = *self.lock().windows.get(task_id)?;
        let left = until.saturating_duration_since(Instant::now());
        (!left.is_zero()).then_some(left)
    }

    /// #2712: the user moved this attended turn to the background
    /// (`true`) or brought it back (`false`). A call asked from now on follows
    /// the new mode; one already waiting in the foreground is upgraded to a
    /// parked wait by `BatchGate::ask`, which listens on
    /// [`Self::background_signal`]. Bringing a turn back does not shorten a
    /// wait that is already parked.
    ///
    /// Returns `None`, changing nothing, when a move to the background comes
    /// after the turn was [settled](Self::settle_reply). Otherwise
    /// `Some(has_channel)`: whether [`Self::note_channel`] was called for the
    /// turn, read under the same lock as the flag write, so a turn closing
    /// in between cannot turn a write the runtime owns into a `false`.
    pub fn set_background(&self, task_id: &str, background: bool) -> Option<bool> {
        let mut g = self.lock();
        if background {
            if g.settled.contains(task_id) {
                return None;
            }
            g.background.insert(task_id.to_string());
            g.reply_owned.insert(task_id.to_string());
            g.background_signal.notify_waiters();
        } else {
            g.background.remove(task_id);
        }
        Some(g.with_channel.contains(task_id))
    }

    /// The client of this attended turn disconnected without moving it to
    /// the background. Moves it there, the way `turn/background` would, but
    /// caps every wait of the turn, parked or not yet, at
    /// [`DISCONNECTED_PARK_MAX`] from now.
    ///
    /// A turn the user already moved to the background keeps its own
    /// deadline: leaving after that was the point. Returns whether it changed
    /// anything; `false` too for a turn already [settled](Self::settle_reply).
    pub fn client_gone(&self, task_id: &str) -> bool {
        let mut g = self.lock();
        if g.settled.contains(task_id)
            || g.disconnected.contains_key(task_id)
            || g.background.contains(task_id)
        {
            return false;
        }
        let wait = g.disconnect_park_max();
        let until = Instant::now() + wait;
        let expires =
            Utc::now() + chrono::Duration::from_std(wait).unwrap_or(chrono::Duration::MAX);
        g.disconnected.insert(task_id.to_string(), until);
        g.background.insert(task_id.to_string());
        g.reply_owned.insert(task_id.to_string());
        for c in g.calls.values_mut().filter(|c| c.task_id == task_id) {
            c.expires_at = c.expires_at.min(expires);
        }
        g.background_signal.notify_waiters();
        true
    }

    /// Until when a wait of this turn may last at most, once its client
    /// disconnected. `None` = no cap: the client is there, or the user moved
    /// the turn to the background themselves.
    pub fn disconnect_cap(&self, task_id: &str) -> Option<Instant> {
        self.lock().disconnected.get(task_id).copied()
    }

    /// How long a call of this turn parked now may wait: what is left of its
    /// disconnect cap, else [`Self::park_max`].
    pub fn park_max_for(&self, task_id: &str) -> Duration {
        match self.disconnect_cap(task_id) {
            Some(until) => until.saturating_duration_since(Instant::now()),
            None => self.park_max(),
        }
    }

    #[cfg(test)]
    pub fn set_disconnect_park_max(&self, d: Duration) {
        self.lock().disconnect_park_max = Some(d);
    }

    /// #2712: the turn is ending; decide, once and atomically with
    /// [`Self::set_background`], whether its reply is the runtime's to write.
    ///
    /// Recorded only for a turn noted by [`Self::note_channel`]: that is the
    /// only kind [`Self::close_window`] later clears, and the only kind a
    /// client can move to the background. A channel turn run without a
    /// stream would otherwise stay in `settled` for the runtime's lifetime.
    pub fn settle_reply(&self, task_id: &str) -> bool {
        let mut g = self.lock();
        if g.with_channel.contains(task_id) {
            g.settled.insert(task_id.to_string());
        }
        g.reply_owned.contains(task_id)
    }

    /// How long an escalated (parked) wait lasts: [`BACKGROUND_PARK_MAX`].
    pub fn park_max(&self) -> Duration {
        #[cfg(test)]
        if let Some(d) = self.lock().park_max {
            return d;
        }
        BACKGROUND_PARK_MAX
    }

    #[cfg(test)]
    pub fn set_park_max(&self, d: Duration) {
        self.lock().park_max = Some(d);
    }

    #[cfg(test)]
    pub fn set_before_announce(&self, probe: impl Fn() + Send + Sync + 'static) {
        self.lock().before_announce = Some(Arc::new(probe));
    }

    /// Run the test probe, if any. Cloned out so it runs without the lock.
    #[cfg(test)]
    pub fn before_announce(&self) {
        let probe = self.lock().before_announce.clone();
        if let Some(probe) = probe {
            probe();
        }
    }

    /// #2770: announce timeout-parked batches through `alert`.
    pub fn set_alert(&self, alert: super::park_alert::ParkAlert) {
        self.lock().alert = Some(alert);
    }

    /// The announcer, if one is set. Cloned out so the write happens
    /// without the lock held.
    pub fn alert(&self) -> Option<super::park_alert::ParkAlert> {
        self.lock().alert.clone()
    }

    /// Fires on every move to the background. Register the `notified()`
    /// future *before* reading [`Self::is_background`], or a move in between
    /// is missed.
    pub fn background_signal(&self) -> Arc<tokio::sync::Notify> {
        self.lock().background_signal.clone()
    }

    /// #2712: this turn belongs to a channel conversation. Noted before the
    /// turn is registered, so no move to the background can precede it.
    /// Read back by [`Self::set_background`].
    pub fn note_channel(&self, task_id: &str) {
        self.lock().with_channel.insert(task_id.to_string());
    }

    /// #2712: whether this turn's reply is the runtime's to write to its
    /// channel (it was moved to the background at some point).
    pub fn owns_reply(&self, task_id: &str) -> bool {
        self.lock().reply_owned.contains(task_id)
    }

    /// Whether an undecided call of this turn must park for a human.
    pub fn is_background(&self, task_id: &str) -> bool {
        self.lock().background.contains(task_id)
    }

    /// The turn is over: no more parking for it, and nothing of it listed.
    pub fn close_window(&self, task_id: &str) {
        let mut g = self.lock();
        g.windows.remove(task_id);
        g.background.remove(task_id);
        g.reply_owned.remove(task_id);
        g.settled.remove(task_id);
        g.with_channel.remove(task_id);
        g.disconnected.remove(task_id);
        g.calls.retain(|_, c| c.task_id != task_id);
    }

    pub fn park(&self, call: ParkedCall) {
        self.lock().calls.insert(call.hitl_id.clone(), call);
    }

    pub fn unpark(&self, hitl_id: &str) {
        self.lock().calls.remove(hitl_id);
    }

    /// Oldest first: the one that has waited longest is the one to answer.
    pub fn list(&self) -> Vec<ParkedCall> {
        let mut v: Vec<_> = self.lock().calls.values().cloned().collect();
        v.sort_by_key(|c| c.parked_at);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, task: &str) -> ParkedCall {
        let now = Utc::now();
        ParkedCall {
            detail: None,
            hitl_id: id.into(),
            task_id: task.into(),
            tool_name: "bash".into(),
            label: "bash: ls".into(),
            parked_at: now,
            expires_at: now,
            channel_id: None,
        }
    }

    #[test]
    fn no_window_means_refuse_at_once() {
        assert_eq!(Parking::default().remaining("t"), None);
    }

    #[test]
    fn a_deadline_earlier_than_the_window_wins() {
        let p = Parking::default();
        p.open_window("t", Duration::from_secs(3600));
        p.clamp_window("t", Some(Instant::now() + Duration::from_secs(5)));
        let left = p.remaining("t").expect("still open");
        assert!(left <= Duration::from_secs(5), "{left:?}");
    }

    #[test]
    fn a_later_deadline_does_not_widen_the_window() {
        let p = Parking::default();
        p.open_window("t", Duration::from_secs(5));
        p.clamp_window("t", Some(Instant::now() + Duration::from_secs(3600)));
        assert!(p.remaining("t").unwrap() <= Duration::from_secs(5));
    }

    #[test]
    fn a_passed_deadline_closes_the_window() {
        let p = Parking::default();
        p.open_window("t", Duration::from_secs(60));
        p.clamp_window("t", Some(Instant::now()));
        assert_eq!(p.remaining("t"), None);
    }

    #[test]
    fn a_gone_client_caps_its_turns_parked_calls_only() {
        let p = Parking::default();
        p.set_disconnect_park_max(Duration::from_secs(60));
        p.park(call("h1", "t1"));
        let mut far = call("h2", "t2");
        far.expires_at = Utc::now() + chrono::Duration::days(7);
        p.park(far);
        let mut far1 = call("h1", "t1");
        far1.expires_at = Utc::now() + chrono::Duration::days(7);
        p.park(far1);
        assert!(p.client_gone("t1"));
        assert!(p.is_background("t1") && p.owns_reply("t1"));
        assert!(p.disconnect_cap("t1").is_some());
        let soon = Utc::now() + chrono::Duration::seconds(61);
        let by_id = |id: &str| p.list().into_iter().find(|c| c.hitl_id == id).unwrap();
        assert!(by_id("h1").expires_at <= soon, "t1 capped");
        assert!(by_id("h2").expires_at > soon, "t2 untouched");
        assert!(p.park_max_for("t1") <= Duration::from_secs(60));
        assert_eq!(p.park_max_for("t2"), BACKGROUND_PARK_MAX);
        // Once: a second disconnect does not push the cap out.
        assert!(!p.client_gone("t1"));
        p.close_window("t1");
        assert!(p.disconnect_cap("t1").is_none());
    }

    #[test]
    fn a_turn_the_user_backgrounded_or_settled_keeps_its_wait() {
        let p = Parking::default();
        p.set_background("moved", true);
        assert!(
            !p.client_gone("moved"),
            "leaving after a move was the point"
        );
        assert!(p.disconnect_cap("moved").is_none());
        p.note_channel("done");
        p.settle_reply("done");
        assert!(!p.client_gone("done"));
        assert!(!p.is_background("done"));
    }

    #[test]
    fn background_is_per_turn_and_ends_with_the_turn() {
        let p = Parking::default();
        assert!(!p.is_background("t1"));
        p.set_background("t1", true);
        assert!(p.is_background("t1"));
        assert!(!p.is_background("t2"));
        p.set_background("t1", false);
        assert!(!p.is_background("t1"));
        p.set_background("t1", true);
        p.close_window("t1");
        assert!(!p.is_background("t1"));
    }

    #[test]
    fn the_reply_stays_the_runtimes_once_backgrounded() {
        let p = Parking::default();
        assert!(!p.owns_reply("t1"));
        p.set_background("t1", true);
        p.set_background("t1", false);
        assert!(p.owns_reply("t1"), "bringing a turn back keeps the write");
        p.close_window("t1");
        assert!(!p.owns_reply("t1"));
    }

    #[test]
    fn a_move_after_the_turn_settled_is_refused() {
        let p = Parking::default();
        p.note_channel("t1");
        p.note_channel("t2");
        assert!(
            !p.settle_reply("t1"),
            "never backgrounded: the client writes"
        );
        assert!(
            p.set_background("t1", true).is_none(),
            "too late to hand the write over"
        );
        assert!(!p.owns_reply("t1"));
        assert!(p.set_background("t2", true).is_some());
        assert!(
            p.settle_reply("t2"),
            "backgrounded first: the runtime writes"
        );
    }

    /// #2748 review: a channel turn run without a stream never closes a
    /// window, so settling it must leave nothing behind to accumulate.
    #[test]
    fn settling_an_unstreamed_turn_keeps_nothing() {
        let p = Parking::default();
        for i in 0..100 {
            assert!(!p.settle_reply(&format!("t{i}")));
        }
        assert!(p.lock().settled.is_empty());
        p.note_channel("s");
        p.settle_reply("s");
        p.close_window("s");
        assert!(
            p.lock().settled.is_empty(),
            "a streamed turn is cleared on close"
        );
    }

    /// #2748 review: the channel answer comes from the move itself, so it
    /// cannot be read after the turn closed and forgot it.
    #[test]
    fn the_move_reports_the_channel_noted_before_it() {
        let p = Parking::default();
        p.note_channel("t1");
        assert_eq!(p.set_background("t1", true), Some(true));
        assert_eq!(p.set_background("t2", true), Some(false));
        p.close_window("t1");
        assert_eq!(
            p.set_background("t1", true),
            Some(false),
            "closing forgets the channel"
        );
    }

    #[test]
    fn closing_a_turn_forgets_only_its_calls() {
        let p = Parking::default();
        p.open_window("t1", Duration::from_secs(60));
        p.park(call("a", "t1"));
        p.park(call("b", "t2"));
        p.close_window("t1");
        assert_eq!(p.remaining("t1"), None);
        let left: Vec<_> = p.list().into_iter().map(|c| c.hitl_id).collect();
        assert_eq!(left, vec!["b".to_string()]);
    }
}
