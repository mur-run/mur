//! In-memory record of recent tasks, keyed by task id.
//!
//! Each entry holds what an A2A v1 `Task` needs beyond its id: the current
//! state, the `contextId` the task belongs to, and when the state last
//! changed. `tasks/get` reads the state; the v1 output layer reads the whole
//! record. Like the state map it replaces, this is in memory only and lost on
//! restart, and the oldest entries are evicted past `MAX_REGISTRY_ENTRIES`.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use mur_common::a2a::TaskState;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use super::MAX_REGISTRY_ENTRIES;
use super::task_subscribers::{SubscribeRefusal, TaskEvent, TaskSubscribers, is_terminal};
use super::task_usage::TaskUsageStore;

/// One task as the registry knows it.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskRecord {
    pub state: TaskState,
    /// The conversation this task belongs to: the caller's `context.task_id`
    /// when it sent one, otherwise the task's own id.
    pub context_id: String,
    /// When `state` last changed.
    pub updated_at: DateTime<Utc>,
    /// Which turn this is. An id can be used again once its turn ends, so two
    /// reads of one id are of the same turn only when this matches.
    pub(crate) turn: u64,
}

/// One task of [`TaskRegistry::snapshot`]. The record and the usage are of the
/// same turn.
#[derive(Debug, Clone)]
pub struct ListedTask {
    pub id: String,
    pub record: TaskRecord,
    pub usage: Option<Value>,
}

#[derive(Debug, Default)]
pub(crate) struct TaskRegistry {
    inner: Mutex<Entries>,
    /// Per-task listeners for the approval park/resume transitions (a v1
    /// stream). Each event carries an ack the listener fires once it has
    /// written the event, so the parker can wait for it.
    watchers: Mutex<HashMap<String, StateWatch>>,
    /// `SubscribeToTask` listeners. Lock order: `inner`, then `subs`.
    pub(super) subs: TaskSubscribers,
    /// Final `Task.usage` per recent task id, for `tasks/get` and the end
    /// event. Written before the end state, and dropped with the state change
    /// that begins the id's next turn, so a read of both under `inner` always
    /// gets one turn's. Lock order: after `inner`, never held with `subs`.
    pub(super) usage: TaskUsageStore,
}

/// One park/resume event: the task's new state, and the ack to fire once
/// the listener has written it.
pub(crate) type StateEvent = (TaskState, oneshot::Sender<()>);
/// A listener, and whether the parker waits for its ack. Only a v1 stream
/// writes the change to its caller, so only it is waited for: a legacy
/// stream's caller never sees the state, and waiting on a forwarder that may
/// be stuck behind a client that does not read would hold back the approval
/// prompt (and its timeout) for good.
type StateWatch = (mpsc::UnboundedSender<StateEvent>, bool);

#[derive(Debug, Default)]
struct Entries {
    by_id: HashMap<String, TaskRecord>,
    /// Insertion order, oldest first, for eviction.
    order: VecDeque<String>,
    /// The last [`TaskRecord::turn`] given out.
    last_turn: u64,
}

impl TaskRegistry {
    fn lock(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record a task entering `state` at the start of a turn. `context_task_id`
    /// is the caller's `context.task_id`, if it sent one.
    ///
    /// The id may be one an earlier turn used. What that turn spent is not
    /// this one's, so it is dropped in the same step.
    pub(crate) fn begin(&self, id: &str, context_task_id: Option<&str>, state: TaskState) {
        let context_id = context_task_id.unwrap_or(id).to_string();
        let mut e = self.lock();
        self.usage.remove(id);
        self.put(&mut e, id, state, Some(context_id), Utc::now());
    }

    /// Move a task to `state`. A task the registry no longer holds (evicted,
    /// or never begun) is recorded afresh with its own id as `context_id`.
    pub(crate) fn transition(&self, id: &str, state: TaskState) {
        self.put(&mut self.lock(), id, state, None, Utc::now());
    }

    /// `e` is `inner`, held by the caller.
    fn put(
        &self,
        e: &mut Entries,
        id: &str,
        state: TaskState,
        context_id: Option<String>,
        now: DateTime<Utc>,
    ) {
        // Under `inner`, so a subscribe either sees the end state or is
        // already listed and hears it.
        if is_terminal(&state) {
            self.subs.end_unless_relayed(id, &state, self.usage.get(id));
        }
        if let Some(rec) = e.by_id.get_mut(id) {
            rec.state = state;
            rec.updated_at = now;
            // Only `begin` passes a context: a new turn under this id.
            if let Some(c) = context_id {
                rec.context_id = c;
                e.last_turn += 1;
                rec.turn = e.last_turn;
            }
            return;
        }
        // Evict before inserting so the map never exceeds the cap.
        while e.by_id.len() >= MAX_REGISTRY_ENTRIES {
            match e.order.pop_front() {
                Some(oldest) => {
                    e.by_id.remove(&oldest);
                }
                None => break,
            }
        }
        e.order.push_back(id.to_string());
        let context_id = context_id.unwrap_or_else(|| id.to_string());
        e.last_turn += 1;
        let turn = e.last_turn;
        e.by_id.insert(
            id.to_string(),
            TaskRecord {
                state,
                context_id,
                updated_at: now,
                turn,
            },
        );
    }

    pub(crate) fn get(&self, id: &str) -> Option<TaskRecord> {
        self.lock().by_id.get(id).cloned()
    }

    /// A task's record and its usage, both of the same turn. Read apart, a new
    /// turn taking the id in between would pair one turn's state with the
    /// other's usage, or with none.
    pub(crate) fn get_with_usage(&self, id: &str) -> Option<(TaskRecord, Option<Value>)> {
        let e = self.lock();
        let rec = e.by_id.get(id)?.clone();
        Some((rec, self.usage.get(id)))
    }

    /// Every held task with its usage, newest first (reverse insertion order).
    /// Insertion order never changes for a task, so a cursor taken from it
    /// stays put while other tasks change state.
    pub(crate) fn snapshot(&self) -> Vec<ListedTask> {
        let e = self.lock();
        e.order
            .iter()
            .rev()
            .filter_map(|id| {
                e.by_id.get(id).map(|r| ListedTask {
                    id: id.clone(),
                    record: r.clone(),
                    usage: self.usage.get(id),
                })
            })
            .collect()
    }

    /// Whether any task is still live (the shutdown idle check). A task
    /// parked on an approval is live: it resumes once answered.
    pub(crate) fn any_working(&self) -> bool {
        self.lock()
            .by_id
            .values()
            .any(|r| matches!(r.state, TaskState::Working | TaskState::InputRequired))
    }

    /// Move a `Working` task to `InputRequired` while it waits on a human.
    /// Any other state is left alone: only a running turn can park.
    ///
    /// Returns the watcher's ack when one was told, so the caller can wait
    /// until the change is on the wire before asking for the approval.
    pub(crate) fn park(&self, id: &str) -> Option<oneshot::Receiver<()>> {
        self.swap(id, TaskState::Working, TaskState::InputRequired)
    }

    /// Move an `InputRequired` task back to `Working` once the wait ends.
    /// A task that has since ended (cancelled, failed) keeps its end state.
    pub(crate) fn resume(&self, id: &str) -> Option<oneshot::Receiver<()>> {
        self.swap(id, TaskState::InputRequired, TaskState::Working)
    }

    fn swap(&self, id: &str, from: TaskState, to: TaskState) -> Option<oneshot::Receiver<()>> {
        {
            let mut e = self.lock();
            let rec = e.by_id.get_mut(id).filter(|r| r.state == from)?;
            rec.state = to.clone();
            rec.updated_at = Utc::now();
            self.subs
                .publish_unless_relayed(id, TaskEvent::State(to.clone()));
        }
        let watchers = self.watchers.lock().unwrap_or_else(|e| e.into_inner());
        let (watch, acked) = watchers.get(id)?;
        let (ack_tx, ack_rx) = oneshot::channel();
        watch.send((to, ack_tx)).ok()?;
        acked.then_some(ack_rx)
    }

    /// Listen for `id`'s park/resume transitions. Replaces any earlier
    /// listener for the same task. `acked`: whether the parker waits until
    /// the listener fires the event's ack (see [`StateWatch`]).
    pub(crate) fn watch(&self, id: &str, acked: bool) -> mpsc::UnboundedReceiver<StateEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.watchers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), (tx, acked));
        rx
    }

    /// Add a `SubscribeToTask` listener to a live task, returning the record
    /// as of that moment. Checked and added under `inner`, so it can never
    /// miss the end of the task, nor a change after the returned record.
    pub(crate) fn subscribe(
        &self,
        id: &str,
    ) -> Result<(TaskRecord, mpsc::Receiver<TaskEvent>), SubscribeRefusal> {
        let e = self.lock();
        let rec = e.by_id.get(id).ok_or(SubscribeRefusal::NotFound)?;
        if is_terminal(&rec.state) {
            return Err(SubscribeRefusal::Ended(rec.state.clone()));
        }
        Ok((rec.clone(), self.subs.add(id)))
    }

    /// A forwarder stopped relaying `id`; see [`TaskSubscribers::release`].
    pub(super) fn release_relay(&self, id: &str) {
        let e = self.lock();
        self.subs
            .release(id, e.by_id.get(id).map(|r| &r.state), self.usage.get(id));
    }

    pub(crate) fn unwatch(&self, id: &str) {
        self.watchers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
    }
}

impl super::TaskRunner {
    /// Listen for `id`'s approval park/resume transitions (a v1 stream's
    /// `INPUT_REQUIRED` status updates). `acked` only for a v1 stream, see
    /// `StateWatch`. Pair with [`Self::unwatch_task_state`].
    pub(crate) fn watch_task_state(
        &self,
        id: &str,
        acked: bool,
    ) -> mpsc::UnboundedReceiver<StateEvent> {
        self.registry.watch(id, acked)
    }

    pub(crate) fn unwatch_task_state(&self, id: &str) {
        self.registry.unwatch(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_id_is_the_callers_context_task_id_when_sent() {
        let r = TaskRegistry::default();
        r.begin("t1", Some("conv-7"), TaskState::Working);
        assert_eq!(r.get("t1").unwrap().context_id, "conv-7");
    }

    #[test]
    fn context_id_falls_back_to_the_tasks_own_id() {
        let r = TaskRegistry::default();
        r.begin("t1", None, TaskState::Working);
        assert_eq!(r.get("t1").unwrap().context_id, "t1");
    }

    #[test]
    fn a_transition_changes_state_bumps_updated_at_and_keeps_context_id() {
        let r = TaskRegistry::default();
        let t0 = Utc::now() - chrono::Duration::seconds(10);
        r.put(
            &mut r.lock(),
            "t1",
            TaskState::Working,
            Some("conv-7".into()),
            t0,
        );
        r.transition("t1", TaskState::Completed);
        let rec = r.get("t1").unwrap();
        assert_eq!(rec.state, TaskState::Completed);
        assert!(rec.updated_at > t0, "updated_at moves on a transition");
        assert_eq!(rec.context_id, "conv-7", "a transition keeps the context");
    }

    #[test]
    fn a_turn_keeps_its_number_until_the_next_one_takes_the_id() {
        let r = TaskRegistry::default();
        r.begin("t1", None, TaskState::Working);
        let first = r.get("t1").unwrap().turn;
        r.park("t1");
        r.resume("t1");
        r.transition("t1", TaskState::Completed);
        assert_eq!(r.get("t1").unwrap().turn, first);
        r.begin("t1", None, TaskState::Working);
        assert_ne!(r.get("t1").unwrap().turn, first);
    }

    #[test]
    fn a_transition_on_an_unknown_task_records_it_with_its_own_context() {
        let r = TaskRegistry::default();
        r.transition("gone", TaskState::Cancelled);
        let rec = r.get("gone").unwrap();
        assert_eq!(rec.state, TaskState::Cancelled);
        assert_eq!(rec.context_id, "gone");
    }

    #[test]
    fn any_working_tracks_live_tasks_only() {
        let r = TaskRegistry::default();
        assert!(!r.any_working());
        r.begin("t1", None, TaskState::Working);
        assert!(r.any_working());
        r.transition("t1", TaskState::Failed);
        assert!(!r.any_working(), "a finished task is not working");
    }

    #[test]
    fn a_parked_task_is_live_and_resumes_to_working() {
        let r = TaskRegistry::default();
        r.begin("t1", None, TaskState::Working);
        r.park("t1");
        assert_eq!(r.get("t1").unwrap().state, TaskState::InputRequired);
        assert!(r.any_working(), "a parked task is still live");
        r.resume("t1");
        assert_eq!(r.get("t1").unwrap().state, TaskState::Working);
    }

    #[test]
    fn park_and_resume_never_overwrite_an_ended_task() {
        let r = TaskRegistry::default();
        r.begin("t1", None, TaskState::Working);
        r.park("t1");
        r.transition("t1", TaskState::Cancelled);
        r.resume("t1");
        assert_eq!(r.get("t1").unwrap().state, TaskState::Cancelled);
        r.park("t1");
        assert_eq!(r.get("t1").unwrap().state, TaskState::Cancelled);
        r.park("unknown");
        assert!(r.get("unknown").is_none(), "park never creates a record");
    }

    #[tokio::test]
    async fn a_watcher_hears_park_and_resume_and_nothing_else() {
        let r = TaskRegistry::default();
        r.begin("t1", None, TaskState::Working);
        assert!(r.park("t1").is_none(), "no watcher, no ack");
        r.resume("t1");
        let mut rx = r.watch("t1", true);
        let ack = r.park("t1").expect("watched park acks");
        let (state, fire) = rx.recv().await.unwrap();
        assert_eq!(state, TaskState::InputRequired);
        fire.send(()).unwrap();
        ack.await.expect("ack arrives");
        r.resume("t1");
        assert_eq!(rx.recv().await.unwrap().0, TaskState::Working);
        r.transition("t1", TaskState::Cancelled);
        assert!(r.resume("t1").is_none(), "an ended task emits nothing");
        r.unwatch("t1");
        r.begin("t1", None, TaskState::Working);
        assert!(r.park("t1").is_none(), "unwatched");
        assert!(rx.recv().await.is_none(), "the listener is closed");
    }

    #[tokio::test]
    async fn an_unacked_watcher_hears_the_change_but_is_never_waited_for() {
        let r = TaskRegistry::default();
        r.begin("t1", None, TaskState::Working);
        let mut rx = r.watch("t1", false);
        assert!(r.park("t1").is_none(), "nothing to wait for");
        assert_eq!(rx.recv().await.unwrap().0, TaskState::InputRequired);
    }

    #[test]
    fn snapshot_is_newest_first_and_ignores_state_changes() {
        let r = TaskRegistry::default();
        r.begin("a", None, TaskState::Working);
        r.begin("b", None, TaskState::Working);
        r.transition("a", TaskState::Completed);
        let ids: Vec<_> = r.snapshot().into_iter().map(|t| t.id).collect();
        assert_eq!(ids, ["b", "a"]);
    }

    #[test]
    fn evicts_the_oldest_past_the_cap() {
        let r = TaskRegistry::default();
        for i in 0..=MAX_REGISTRY_ENTRIES {
            r.begin(&format!("t{i}"), None, TaskState::Working);
        }
        assert!(r.get("t0").is_none(), "oldest evicted past the cap");
        assert!(r.get(&format!("t{MAX_REGISTRY_ENTRIES}")).is_some());
        assert_eq!(r.lock().by_id.len(), MAX_REGISTRY_ENTRIES);
        assert_eq!(r.lock().order.len(), MAX_REGISTRY_ENTRIES);
    }
}
