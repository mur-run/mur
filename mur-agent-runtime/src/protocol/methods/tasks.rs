//! tasks/* handlers.

use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};
use crate::protocol::v1_task::to_v1_task;
use crate::task_runner::TaskRunner;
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
            .and_then(|p| p.get("id").and_then(|v| v.as_str().map(String::from)))
            .ok_or_else(|| HandlerError::InvalidParams("missing id".into()))?;
        if ctx.wire == WireVersion::V1 {
            return self.get_v1(id);
        }
        match self.runner.get_state(&id) {
            Some(state) => {
                let mut out = json!({"id": id, "state": legacy_state(state)});
                // Present once the turn has ended: what it really spent, so a
                // caller whose reply was lost can still account it (#2083).
                if let Some(usage) = self.runner.get_usage(&id) {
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
    /// The v1 `Task`: `id`, `contextId`, `status { state, timestamp }`. The
    /// turn's real spend, once known, rides in `metadata.usage` — v1 has no
    /// top-level `usage`, and dropping it would undo #2083 for v1 callers.
    fn get_v1(&self, id: String) -> Result<Value, HandlerError> {
        let record = self
            .runner
            .get_record(&id)
            .ok_or_else(|| HandlerError::TaskNotFound(id.clone()))?;
        let mut out = serde_json::to_value(to_v1_task(&id, &record))
            .map_err(|e| HandlerError::Internal(e.to_string()))?;
        if let Some(usage) = self.runner.get_usage(&id) {
            out["metadata"] = json!({ "usage": usage });
        }
        Ok(out)
    }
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
        _ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        let id = params
            .and_then(|p| p.get("id").and_then(|v| v.as_str().map(String::from)))
            .ok_or_else(|| HandlerError::InvalidParams("missing id".into()))?;
        self.runner
            .cancel(&id)
            .await
            .map_err(|_| HandlerError::TaskNotFound(id.clone()))?;
        Ok(json!({"id": id, "state": "cancelled"}))
    }
}

pub struct TasksListHandler {
    _runner: Arc<TaskRunner>,
}

impl TasksListHandler {
    pub fn new(r: Arc<TaskRunner>) -> Self {
        Self { _runner: r }
    }
}

#[async_trait]
impl MethodHandler for TasksListHandler {
    async fn handle(
        &self,
        _params: Option<Value>,
        _ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        // P0a: return empty list; full history comes when we persist TaskRunner state.
        Ok(json!([]))
    }
}

#[cfg(test)]
#[path = "tasks_tests.rs"]
mod tests;
