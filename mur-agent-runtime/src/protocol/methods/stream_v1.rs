//! `SendStreamingMessage` — A2A v1 streaming over MUR's newline transports.
//!
//! Binding (spec 9.4.2, carried over a line-framed socket instead of SSE):
//! every stream event is one line holding a full JSON-RPC response whose
//! `result` is a `StreamResponse` and whose `id` is the request's. The first
//! event is the `task`; token deltas follow as `artifactUpdate`s; the last
//! line is the dispatcher's own response, a `statusUpdate` with the terminal
//! state, after which the stream is closed.
//!
//! Only a caller that declares `a2a_version: "1.0"` may open one (decision
//! A1). A v1 stream carries no JSON-RPC notification at all: an official v1
//! client fails the stream on one. `message/delta` and `turn/heartbeat` are
//! not sent; the approval prompt is folded into a `statusUpdate` (see
//! [`super::stream_v1_sink`]).
//!
//! When the task parks on an approval the stream carries a `statusUpdate`
//! with `TASK_STATE_INPUT_REQUIRED`, then another holding the prompt under
//! `metadata["mur.notification"]`, and one with `TASK_STATE_WORKING` once
//! the wait ends.

use crate::llm::StreamDelta;
use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};
use crate::protocol::methods::message_send::{CANNOT_START, MessageSendHandler};
use crate::protocol::v1_task::v1_state_name;
use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use mur_common::WireVersion;
use mur_common::a2a::Task;
use serde_json::{Value, json};

/// The v1 method name.
pub const SEND_STREAMING_MESSAGE: &str = mur_common::build::SEND_STREAMING_MESSAGE_METHOD;

/// Key under an artifact's `metadata` marking model reasoning, which v1 has
/// no field for.
const THINKING_KEY: &str = "mur.thinking";

/// Frame builder for one v1 stream. Remembers which artifacts it opened so it
/// can mark each one's last chunk at the end.
#[derive(Debug, Clone)]
pub(crate) struct V1Stream {
    request_id: Value,
    task_id: String,
    context_id: String,
    reply_open: bool,
    thinking_open: bool,
}

impl V1Stream {
    pub(crate) fn new(request_id: Value, task_id: &str, context_id: Option<&str>) -> Self {
        Self {
            request_id,
            task_id: task_id.to_string(),
            context_id: context_id.unwrap_or(task_id).to_string(),
            reply_open: false,
            thinking_open: false,
        }
    }

    fn frame(&self, result: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": self.request_id, "result": result })
    }

    fn artifact_id(&self, thinking: bool) -> String {
        let kind = if thinking { "thinking" } else { "reply" };
        format!("{}-{kind}", self.task_id)
    }

    /// The opening event: the task, `WORKING`.
    pub(crate) fn opening(&self) -> Value {
        self.opening_as(&mur_common::a2a::TaskState::Working)
    }

    /// The opening event in a given state — `FAILED` for a task the
    /// dispatch preflight refused before it started.
    pub(crate) fn opening_as(&self, state: &mur_common::a2a::TaskState) -> Value {
        self.frame(json!({ "task": {
            "id": self.task_id,
            "contextId": self.context_id,
            "status": { "state": v1_state_name(state), "timestamp": now() },
        }}))
    }

    /// One token delta as an `artifactUpdate`. The first chunk of an
    /// artifact starts it; later ones append.
    pub(crate) fn delta(&mut self, d: &StreamDelta) -> Value {
        let open = if d.thinking {
            &mut self.thinking_open
        } else {
            &mut self.reply_open
        };
        let append = *open;
        *open = true;
        let mut artifact = json!({
            "artifactId": self.artifact_id(d.thinking),
            "parts": [{ "text": d.text }],
        });
        if d.thinking {
            artifact["metadata"] = json!({ THINKING_KEY: true });
        }
        self.frame(json!({ "artifactUpdate": {
            "taskId": self.task_id,
            "contextId": self.context_id,
            "artifact": artifact,
            "append": append,
            "lastChunk": false,
        }}))
    }

    /// A mid-turn state change (approval park/resume) as a `statusUpdate`.
    pub(crate) fn status(&self, state: &mur_common::a2a::TaskState) -> Value {
        self.frame(json!({ "statusUpdate": {
            "taskId": self.task_id,
            "contextId": self.context_id,
            "status": { "state": v1_state_name(state), "timestamp": now() },
        }}))
    }

    /// An empty `lastChunk` for every artifact this stream opened.
    pub(crate) fn closing(&self) -> Vec<Value> {
        [(self.thinking_open, true), (self.reply_open, false)]
            .into_iter()
            .filter(|(open, _)| *open)
            .map(|(_, thinking)| {
                self.frame(json!({ "artifactUpdate": {
                    "taskId": self.task_id,
                    "contextId": self.context_id,
                    "artifact": { "artifactId": self.artifact_id(thinking), "parts": [] },
                    "append": true,
                    "lastChunk": true,
                }}))
            })
            .collect()
    }
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Accept a v1 `Message` (`ROLE_USER`, parts without a `kind`) by rewriting
/// it into the legacy shape the runner reads. A legacy message passes through.
pub(crate) fn normalize_message(p: &mut Value) {
    let Some(msg) = p.get_mut("message").and_then(Value::as_object_mut) else {
        return;
    };
    if let Some(role) = msg.get("role").and_then(Value::as_str)
        && let Some(short) = role.strip_prefix("ROLE_")
    {
        let short = short.to_ascii_lowercase();
        msg.insert("role".into(), json!(short));
    }
    if let Some(parts) = msg.get_mut("parts").and_then(Value::as_array_mut) {
        for part in parts.iter_mut().filter_map(Value::as_object_mut) {
            if !part.contains_key("kind") && part.contains_key("text") {
                part.insert("kind".into(), json!("text"));
            }
        }
    }
}

/// The terminal event of a stream over a task that ran: `state` is the end
/// state the turn reported, `context_id` the one the opening frame named,
/// and the spend is the runner's for `id` once known.
pub(crate) fn terminal_update(
    runner: &crate::task_runner::TaskRunner,
    id: &str,
    state: &mur_common::a2a::TaskState,
    context_id: &str,
) -> Value {
    let mut update = json!({
        "taskId": id,
        "contextId": context_id,
        "status": { "state": v1_state_name(state), "timestamp": now() },
    });
    if let Some(usage) = runner.get_usage(id) {
        update["metadata"] = json!({ "usage": usage });
    }
    json!({ "statusUpdate": update })
}

pub struct SendStreamingMessageHandler {
    inner: MessageSendHandler,
}

impl SendStreamingMessageHandler {
    pub fn new(inner: MessageSendHandler) -> Self {
        Self { inner }
    }

    /// The terminal event: the task's end state, with its spend under
    /// `metadata.usage` once known.
    ///
    /// `context_id` is the one the opening frame named (the caller's
    /// `context.task_id`, else the task id): the stream owns its context, so
    /// a registry record is never asked for it. That record may not be this
    /// stream's — a refused request can reuse an id the registry still holds,
    /// and a long turn's record can be evicted and recreated under its own id.
    ///
    /// For the same reason a task the preflight refused ends in its own
    /// state and usage: the runner's record and spend under that id belong
    /// to an earlier turn. Only a turn that ran reads them.
    fn terminal(&self, task: &Task, context_id: &str) -> Value {
        let runner = self.inner.runner();
        let ran = !refused_before_start(task);
        let state = match runner.get_record(&task.id).filter(|_| ran) {
            Some(r) => v1_state_name(&r.state),
            None => v1_state_name(&task.state),
        };
        let usage = ran
            .then(|| runner.get_usage(&task.id))
            .flatten()
            .or_else(|| task.usage.clone());
        let mut update = json!({
            "taskId": task.id,
            "contextId": context_id,
            "status": { "state": state, "timestamp": now() },
        });
        if let Some(usage) = usage {
            update["metadata"] = json!({ "usage": usage });
        }
        json!({ "statusUpdate": update })
    }
}

/// Whether the dispatch preflight refused `task` before it started — it
/// then never entered the registry, so any record under its id is another's.
fn refused_before_start(task: &Task) -> bool {
    task.error.as_ref().is_some_and(|e| e.code == CANNOT_START)
}

#[async_trait]
impl MethodHandler for SendStreamingMessageHandler {
    async fn handle(
        &self,
        params: Option<Value>,
        ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        if ctx.wire != WireVersion::V1 {
            return Err(HandlerError::InvalidRequest(format!(
                "{SEND_STREAMING_MESSAGE} needs a2a_version \"1.0\"; use message/send"
            )));
        }
        // A stream is per connection. The baked fallback notifier fans out to
        // every socket client, so it must never carry this caller's frames.
        if ctx.notifier.is_none() {
            return Err(HandlerError::UnsupportedCapability(format!(
                "{SEND_STREAMING_MESSAGE} needs a connection that carries frames \
                 (the unix socket, stdio or Noise TCP); this transport does not"
            )));
        }
        let mut p = params.ok_or_else(|| HandlerError::InvalidParams("missing params".into()))?;
        normalize_message(&mut p);
        let request_id = ctx.request_id.clone().unwrap_or(Value::Null);
        // The same context `V1Stream::new` opens with: the caller's
        // `context.task_id`, else the turn's own id.
        let context_id = p
            .pointer("/context/task_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let task = self.inner.run_turn(p, ctx, Some(request_id)).await?;
        let context_id = context_id.unwrap_or_else(|| task.id.clone());
        Ok(self.terminal(&task, &context_id))
    }
}

#[cfg(test)]
#[path = "stream_v1_tests.rs"]
mod tests;
