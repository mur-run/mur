//! tasks/* handlers.

use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};
use crate::protocol::v1_task::{V1TaskView, to_v1_task_full};
use crate::task_runner::{CancelRefusal, TaskRecord, TaskRunner};
use async_trait::async_trait;
use mur_common::WireVersion;
use mur_common::a2a::TaskState;
use serde_json::{Value, json};
use std::sync::Arc;

pub struct TasksGetHandler {
    runner: Arc<TaskRunner>,
}

impl TasksGetHandler {
    pub fn new(r: Arc<TaskRunner>) -> Self {
        Self { runner: r }
    }
}

#[async_trait]
impl MethodHandler for TasksGetHandler {
    async fn handle(
        &self,
        params: Option<Value>,
        ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        let id = params
            .as_ref()
            .and_then(|p| p.get("id").and_then(|v| v.as_str().map(String::from)))
            .ok_or_else(|| HandlerError::InvalidParams("missing id".into()))?;
        if ctx.wire == WireVersion::V1 {
            let view = V1TaskView {
                history_length: history_length(params.as_ref())?,
                artifacts: true,
            };
            return self.get_v1(id, view);
        }
        match self.runner.get_record_with_usage(&id) {
            Some((record, usage)) => {
                let mut out = json!({"id": id, "state": legacy_state(record.state)});
                // Present once the turn has ended: what it really spent, so a
                // caller whose reply was lost can still account it (#2083).
                if let Some(usage) = usage {
                    out["usage"] = usage;
                }
                Ok(out)
            }
            None => Err(HandlerError::TaskNotFound(id)),
        }
    }
}

/// The state a legacy caller sees. The v1-only states fold into the nearest
/// legacy one: a parked task is still `working`, a rejected one `failed`.
/// Legacy clients match on the five original spellings and nothing else.
pub(super) fn legacy_state(state: TaskState) -> TaskState {
    match state {
        TaskState::InputRequired => TaskState::Working,
        TaskState::Rejected => TaskState::Failed,
        s => s,
    }
}

impl TasksGetHandler {
    /// The full v1 `Task`. The turn's real spend, once known, rides in
    /// `metadata.usage` — v1 has no top-level `usage`, and dropping it would
    /// undo #2083 for v1 callers.
    fn get_v1(&self, id: String, view: V1TaskView) -> Result<Value, HandlerError> {
        let (record, usage) = self
            .runner
            .get_record_with_usage(&id)
            .ok_or_else(|| HandlerError::TaskNotFound(id.clone()))?;
        Ok(v1_task_json(&self.runner, &id, &record, usage, view))
    }
}

/// v1 `historyLength`: absent or null is every message; a negative value is
/// refused.
pub(super) fn history_length(params: Option<&Value>) -> Result<Option<usize>, HandlerError> {
    match params.and_then(|p| p.get("historyLength")) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(|n| Some(n as usize))
            .ok_or_else(|| HandlerError::InvalidParams(format!("historyLength {v} is not >= 0"))),
    }
}

/// One task in the full v1 shape: history and artifacts from what the turn
/// recorded, spend under `metadata.usage` once the turn has ended. Shared by
/// `tasks/get`, `tasks/list` and `tasks/cancel`. `usage` is read with `record`,
/// so both are of the same turn.
pub(super) fn v1_task_json(
    runner: &TaskRunner,
    id: &str,
    record: &TaskRecord,
    usage: Option<Value>,
    view: V1TaskView,
) -> Value {
    let contents = runner.get_contents(id);
    to_v1_task_full(id, record, contents.as_ref(), usage, view)
}

pub struct TasksCancelHandler {
    runner: Arc<TaskRunner>,
}

impl TasksCancelHandler {
    pub fn new(r: Arc<TaskRunner>) -> Self {
        Self { runner: r }
    }
}

#[async_trait]
impl MethodHandler for TasksCancelHandler {
    async fn handle(
        &self,
        params: Option<Value>,
        ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        let id = params
            .and_then(|p| p.get("id").and_then(|v| v.as_str().map(String::from)))
            .ok_or_else(|| HandlerError::InvalidParams("missing id".into()))?;
        if ctx.wire == WireVersion::V1 {
            return self.cancel_v1(id).await;
        }
        self.runner
            .cancel(&id)
            .await
            .map_err(|_| HandlerError::TaskNotFound(id.clone()))?;
        Ok(json!({"id": id, "state": "cancelled"}))
    }
}

impl TasksCancelHandler {
    /// v1 `CancelTask`: the result is the `Task`. An unknown task is
    /// `TaskNotFoundError`; one that has already ended, or has no live
    /// generation to stop, is `TaskNotCancelableError`.
    async fn cancel_v1(&self, id: String) -> Result<Value, HandlerError> {
        let cancelled = self
            .runner
            .cancel_turn(&id)
            .await
            .map_err(|why| match why {
                CancelRefusal::NotFound => HandlerError::TaskNotFound(id.clone()),
                CancelRefusal::Ended(state) => HandlerError::TaskNotCancelable(format!(
                    "task {id} has ended ({})",
                    crate::protocol::v1_task::v1_state_name(&state)
                )),
                CancelRefusal::NotCancellable => {
                    HandlerError::TaskNotCancelable(format!("task {id} not cancellable"))
                }
            })?;
        // The cancel lands when the turn notices it; report the task as it
        // stands then, ended if the turn has already caught up. The next turn
        // may have taken the id by now, and says nothing about this one.
        let (mut record, usage) = self
            .runner
            .get_record_with_usage(&id)
            .filter(|(now, _)| now.turn == cancelled.turn)
            .unwrap_or((cancelled, None));
        if !crate::task_runner::is_terminal_state(&record.state) {
            record.state = TaskState::Cancelled;
        }
        Ok(v1_task_json(
            &self.runner,
            &id,
            &record,
            usage,
            V1TaskView::FULL,
        ))
    }
}

pub use super::tasks_list::TasksListHandler;

#[cfg(test)]
#[path = "tasks_tests.rs"]
mod tests;
