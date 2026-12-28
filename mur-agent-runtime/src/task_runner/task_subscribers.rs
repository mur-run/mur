//! Live listeners on a running task, for the A2A v1 `SubscribeToTask`.
//!
//! A subscriber gets the task's events from the moment it subscribes: token
//! deltas, approval park/resume states, and finally the end state. Who
//! publishes depends on the turn:
//!
//! - A turn started over a connection that carries frames has a forwarder
//!   (`message_send::run_turn`) that already orders deltas against park and
//!   resume. It holds a [`TaskRelay`] and publishes everything, then ends the
//!   subscribers when it stops, after the last delta.
//! - Any other turn has no deltas to order. The registry publishes its
//!   park/resume states directly and ends the subscribers when the task
//!   reaches a terminal state.
//!
//! Each subscriber has a bounded queue. One that falls that far behind is
//! dropped rather than stalling the turn; it sees its queue close without
//! an end event and tells its caller to resubscribe.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use mur_common::a2a::TaskState;
use serde_json::Value;
use tokio::sync::mpsc;

use super::TaskRegistry;
use crate::llm::StreamDelta;

/// Events a subscriber can fall behind by before it is dropped.
pub(crate) const SUBSCRIBER_CAP: usize = 1024;

/// One event on a subscribed task.
#[derive(Debug, Clone)]
pub(crate) enum TaskEvent {
    Delta(StreamDelta),
    /// A mid-turn change: parked on an approval, or resumed.
    State(TaskState),
    /// The task ended in `state`, having spent `usage`. Always the last event.
    /// It carries the spend because the id is released once the turn's reply
    /// is out: a subscriber looking it up later could find another turn's.
    End {
        state: TaskState,
        usage: Option<Value>,
    },
}

/// Why a task cannot be subscribed to.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SubscribeRefusal {
    NotFound,
    /// Already in this terminal state (spec 9.4.6: an error, not an empty
    /// stream).
    Ended(TaskState),
}

/// The states after which a task never changes again.
pub(crate) fn is_terminal(state: &TaskState) -> bool {
    matches!(
        state,
        TaskState::Completed | TaskState::Failed | TaskState::Cancelled | TaskState::Rejected
    )
}

#[derive(Debug, Default)]
struct Hub {
    /// A forwarder publishes this task's events and ends its subscribers.
    relayed: bool,
    subs: Vec<mpsc::Sender<TaskEvent>>,
}

#[derive(Debug, Default)]
pub(crate) struct TaskSubscribers {
    hubs: Mutex<HashMap<String, Hub>>,
}

impl TaskSubscribers {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Hub>> {
        self.hubs.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn add(&self, id: &str) -> mpsc::Receiver<TaskEvent> {
        let (tx, rx) = mpsc::channel(SUBSCRIBER_CAP);
        self.lock().entry(id.to_string()).or_default().subs.push(tx);
        rx
    }

    /// Hand `ev` to every subscriber of `id`, dropping any that is gone or
    /// full.
    pub(super) fn publish(&self, id: &str, ev: TaskEvent) {
        let mut hubs = self.lock();
        let Some(hub) = hubs.get_mut(id) else { return };
        hub.subs.retain(|s| s.try_send(ev.clone()).is_ok());
    }

    /// The registry's park/resume path: only for a task no forwarder
    /// relays; a forwarder publishes these itself, in order with its deltas.
    pub(super) fn publish_unless_relayed(&self, id: &str, ev: TaskEvent) {
        let mut hubs = self.lock();
        let Some(hub) = hubs.get_mut(id).filter(|h| !h.relayed) else {
            return;
        };
        hub.subs.retain(|s| s.try_send(ev.clone()).is_ok());
    }

    fn claim(&self, id: &str) {
        self.lock().entry(id.to_string()).or_default().relayed = true;
    }

    fn unclaim(&self, id: &str) {
        if let Some(hub) = self.lock().get_mut(id) {
            hub.relayed = false;
        }
    }

    /// End every subscriber of `id` with `state` and `usage`, and forget the
    /// task.
    fn finish(&self, id: &str, state: &TaskState, usage: Option<Value>) {
        let Some(hub) = self.lock().remove(id) else {
            return;
        };
        for s in hub.subs {
            let _ = s.try_send(TaskEvent::End {
                state: state.clone(),
                usage: usage.clone(),
            });
        }
    }

    /// The forwarder is done: end the subscribers if the task has ended,
    /// else let the registry end them. The caller holds `inner`, so the
    /// task cannot end between the check and the hand-back.
    pub(super) fn release(&self, id: &str, state: Option<&TaskState>, usage: Option<Value>) {
        match state.filter(|s| is_terminal(s)) {
            Some(s) => self.finish(id, s, usage),
            None => self.unclaim(id),
        }
    }

    /// The registry's end path: only for a task no forwarder relays, whose
    /// forwarder would otherwise be overtaken by this end event.
    pub(super) fn end_unless_relayed(&self, id: &str, state: &TaskState, usage: Option<Value>) {
        let relayed = self.lock().get(id).is_some_and(|h| h.relayed);
        if !relayed {
            self.finish(id, state, usage);
        }
    }
}

/// A forwarder's hold on a task's subscribers. Dropping it ends them when
/// the task has ended, and otherwise hands the end back to the registry, so
/// a forwarder that stops early (or panics) never strands a subscriber.
pub(crate) struct TaskRelay {
    registry: Arc<TaskRegistry>,
    id: String,
}

impl TaskRelay {
    pub(crate) fn publish(&self, ev: TaskEvent) {
        self.registry.subs.publish(&self.id, ev);
    }
}

impl Drop for TaskRelay {
    fn drop(&mut self) {
        self.registry.release_relay(&self.id);
    }
}

impl super::TaskRunner {
    /// Subscribe to a live task's events (`SubscribeToTask`).
    pub(crate) fn subscribe_task(
        &self,
        id: &str,
    ) -> Result<(super::TaskRecord, mpsc::Receiver<TaskEvent>), SubscribeRefusal> {
        self.registry.subscribe(id)
    }

    /// Become the publisher of `id`'s events for the rest of its turn. Take
    /// it before the turn starts so its end never races the relay.
    pub(crate) fn relay_task_events(&self, id: &str) -> TaskRelay {
        self.registry.subs.claim(id);
        TaskRelay {
            registry: self.registry.clone(),
            id: id.to_string(),
        }
    }
}

#[cfg(test)]
#[path = "task_subscribers_tests.rs"]
mod tests;
