//! A2A v1 `INPUT_REQUIRED`: while a turn waits on a human approval its task
//! shows as parked, and returns to `Working` once the wait ends (answered,
//! timed out, or parked for another terminal). The `tool/approval_needed`
//! notification is unchanged; this only adds the task state beside it.

use std::collections::HashMap;

use super::GuardedToolCall;
use crate::hitl::HitlDecision;
use crate::hitl::batch::{BatchGate, PendingCall};

impl GuardedToolCall {
    /// [`BatchGate::ask`] with the task marked `InputRequired` for the wait.
    pub(super) async fn ask_parked(
        &self,
        task_id: &str,
        gate: &BatchGate<'_>,
        ask: Vec<PendingCall>,
    ) -> HashMap<String, HitlDecision> {
        if ask.is_empty() {
            return HashMap::new();
        }
        let registry = self.task_registry.as_deref();
        // Wait for a v1 stream to carry the change before the approval
        // prompt goes out, so `INPUT_REQUIRED` precedes the ask on the wire.
        // A listener that went away drops the ack, which ends the wait. A
        // legacy stream hands back no ack, so its prompt is never held.
        if let Some(ack) = registry.and_then(|r| r.park(task_id)) {
            let _ = ack.await;
        }
        let out = gate.ask(ask).await;
        if let Some(ack) = registry.and_then(|r| r.resume(task_id)) {
            let _ = ack.await;
        }
        out
    }
}
