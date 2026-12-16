//! `SubscribeToTask` — A2A v1 (spec 9.4.6): stream a running task's events
//! to a second connection.
//!
//! The stream has the same shape as `SendStreamingMessage`: the `task` as it
//! stands when the caller subscribes, then `artifactUpdate`s and approval
//! `statusUpdate`s as they happen, an empty `lastChunk` per artifact this
//! stream opened, and last the method response, a `statusUpdate` with the
//! terminal state. Events before the subscription are not replayed: an
//! artifact this stream first sees mid-reply starts there, `append: false`.
//!
//! A task that has already ended is refused with `UnsupportedOperationError`
//! (-32004), not given an empty stream. An unknown or evicted task is
//! `TaskNotFoundError`. Access is the owner's, or the peer that submitted
//! the task, as for `tasks/get`.

use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};
use crate::protocol::methods::stream_v1::{V1Stream, terminal_update};
use crate::protocol::v1_task::v1_state_name;
use crate::task_runner::TaskRunner;
use crate::task_runner::task_subscribers::{SubscribeRefusal, TaskEvent};
use async_trait::async_trait;
use mur_common::WireVersion;
use serde_json::Value;
use std::sync::Arc;

/// The v1 method name.
pub const SUBSCRIBE_TO_TASK: &str = mur_common::build::SUBSCRIBE_TO_TASK_METHOD;

pub struct SubscribeToTaskHandler {
    runner: Arc<TaskRunner>,
}

impl SubscribeToTaskHandler {
    pub fn new(runner: Arc<TaskRunner>) -> Self {
        Self { runner }
    }
}

#[async_trait]
impl MethodHandler for SubscribeToTaskHandler {
    async fn handle(
        &self,
        params: Option<Value>,
        ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        if ctx.wire != WireVersion::V1 {
            return Err(HandlerError::InvalidRequest(format!(
                "{SUBSCRIBE_TO_TASK} needs a2a_version \"1.0\""
            )));
        }
        // Same rule as `SendStreamingMessage`: the fallback notifier fans out
        // to every socket client, so a stream needs a per-connection sink.
        let Some(notifier) = ctx.notifier.clone() else {
            return Err(HandlerError::UnsupportedCapability(format!(
                "{SUBSCRIBE_TO_TASK} needs a connection that carries frames \
                 (the unix socket, stdio or Noise TCP); this transport does not"
            )));
        };
        let id = params
            .as_ref()
            .and_then(|p| p.get("id"))
            .and_then(Value::as_str)
            .ok_or_else(|| HandlerError::InvalidParams("missing id".into()))?
            .to_string();
        let (record, mut rx) = self.runner.subscribe_task(&id).map_err(|r| match r {
            SubscribeRefusal::NotFound => HandlerError::TaskNotFound(id.clone()),
            SubscribeRefusal::Ended(state) => HandlerError::UnsupportedOperation(format!(
                "task {id} has ended ({}); read it with GetTask",
                v1_state_name(&state)
            )),
        })?;
        let request_id = ctx.request_id.clone().unwrap_or(Value::Null);
        let mut stream = V1Stream::new(request_id, &id, Some(&record.context_id));
        if notifier
            .send(stream.opening_as(&record.state))
            .await
            .is_err()
        {
            // The caller is gone; dropping `rx` unsubscribes it.
            return Err(HandlerError::Internal("subscriber disconnected".into()));
        }
        while let Some(ev) = rx.recv().await {
            let frame = match ev {
                TaskEvent::Delta(d) => stream.delta(&d),
                TaskEvent::State(s) => stream.status(&s),
                TaskEvent::End(state) => {
                    for frame in stream.closing() {
                        let _ = notifier.send(frame).await;
                    }
                    return Ok(terminal_update(
                        &self.runner,
                        &id,
                        &state,
                        &record.context_id,
                    ));
                }
            };
            if notifier.send(frame).await.is_err() {
                return Err(HandlerError::Internal("subscriber disconnected".into()));
            }
        }
        // Closed without an end: this subscriber fell too far behind and was
        // dropped so it could not stall the turn.
        Err(HandlerError::ServerBusy(format!(
            "{SUBSCRIBE_TO_TASK}: fell behind task {id}'s events; subscribe again"
        )))
    }
}

#[cfg(test)]
#[path = "subscribe_v1_tests.rs"]
mod tests;
