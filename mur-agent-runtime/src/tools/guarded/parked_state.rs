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
        if let Some(r) = registry {
            r.park(task_id);
        }
        let out = gate.ask(ask).await;
        if let Some(r) = registry {
            r.resume(task_id);
        }
        out
    }
}
