use super::*;

/// A tool-step notification received from the runtime during a streaming turn.
/// Emitted by the runtime as `step/started` and `step/completed` JSON-RPC
/// notifications; parsed by [`parse_step`] and forwarded via the `on_step`
/// callback of [`dial_message_streaming`].
#[derive(Debug)]
pub enum StepEvent {
    /// The agent started executing a tool call.
    Started {
        step_id: String,
        task_id: String,
        name: String,
        args: Value,
    },
    /// A tool call finished.
    Completed {
        step_id: String,
        task_id: String,
        ok: bool,
        output: String,
        truncated: bool,
        full_len: usize,
        error: Option<String>,
        duration_ms: u64,
        /// The sandbox refused to run this call (e.g. a denied write). Distinct
        /// from a legitimate non-zero exit (`ok: false`); an older runtime that
        /// doesn't send this key is treated as not-denied.
        denied: bool,
        /// The call yielded and the command is still running (a runtime ≥ the
        /// bash-yield release sends this; older ones omit it = not running).
        running: bool,
    },
    /// Tokens the model received for a finished call, counted by the runtime
    /// after its post-tool hooks (compression, redaction) rewrote the result.
    /// Arrives after `Completed`; an older runtime never sends it.
    Tokens {
        step_id: String,
        task_id: String,
        tokens: usize,
    },
    /// The egress proxy refused a scoped MCP server a host (#1907). Not tied
    /// to a step: it arrives on the runtime's broadcast while a turn streams.
    EgressDenied(mur_common::egress_event::EgressDenied),
    /// #2770: approvals of this turn nobody answered in time were parked, not
    /// denied. `timeout_ms` is their new wait, counted from receipt.
    /// `reason` says why; a runtime that sends none reads `Unknown`.
    ApprovalExtended {
        task_id: String,
        hitl_ids: Vec<String>,
        timeout_ms: u64,
        reason: ParkReason,
    },
    /// The turn waits for an earlier one in its conversation (`queued`), or
    /// that wait just ended. A runtime predating the notice never sends it.
    Queued { task_id: String, queued: bool },
    /// A reviewer release is in force: its undo works from now on.
    ReviewerReleased {
        task_id: String,
        hitl_id: String,
        label: String,
    },
}

/// Parse the `params` of a `tool/reviewer_released` notification.
pub fn parse_reviewer_released(p: &Value) -> Option<StepEvent> {
    let s = |k: &str| p.get(k)?.as_str().map(str::to_string);
    Some(StepEvent::ReviewerReleased {
        task_id: s("task_id")?,
        hitl_id: s("hitl_id")?,
        label: s("label")?,
    })
}

/// Parse the `params` of a `turn/queued` notification.
pub fn parse_turn_queued(p: &Value) -> Option<StepEvent> {
    Some(StepEvent::Queued {
        task_id: p.get("task_id")?.as_str()?.to_string(),
        queued: p.get("queued")?.as_bool()?,
    })
}

/// Parse the `params` of a `tool/approval_extended` notification.
pub fn parse_approval_extended(p: &Value) -> Option<StepEvent> {
    Some(StepEvent::ApprovalExtended {
        task_id: p.get("task_id")?.as_str()?.to_string(),
        hitl_ids: p
            .get("hitl_ids")?
            .as_array()?
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        timeout_ms: p.get("timeout_ms")?.as_u64()?,
        reason: ParkReason::from_wire(p.get("reason").and_then(Value::as_str)),
    })
}

/// Parse the `params` of a `step/tokens` notification, or `None` when the
/// frame lacks the count (nothing to show, so nothing to forward).
pub fn parse_step_tokens(p: &Value) -> Option<StepEvent> {
    let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let tokens = p.get("tokens").and_then(Value::as_u64)? as usize;
    Some(StepEvent::Tokens {
        step_id: s("step_id"),
        task_id: s("task_id"),
        tokens,
    })
}

/// Parse the `params` of a `step/started` (`completed = false`) or
/// `step/completed` (`completed = true`) JSON-RPC notification into a
/// [`StepEvent`].
pub fn parse_step(p: &Value, completed: bool) -> StepEvent {
    let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let step_id = s("step_id");
    let task_id = s("task_id");
    if completed {
        StepEvent::Completed {
            step_id,
            task_id,
            ok: p.get("ok").and_then(Value::as_bool).unwrap_or(true),
            output: s("output"),
            truncated: p.get("truncated").and_then(Value::as_bool).unwrap_or(false),
            full_len: p.get("full_len").and_then(Value::as_u64).unwrap_or(0) as usize,
            error: p.get("error").and_then(Value::as_str).map(str::to_string),
            duration_ms: p.get("duration_ms").and_then(Value::as_u64).unwrap_or(0),
            denied: p.get("denied").and_then(Value::as_bool).unwrap_or(false),
            running: p.get("running").and_then(Value::as_bool).unwrap_or(false),
        }
    } else {
        StepEvent::Started {
            step_id,
            task_id,
            name: s("name"),
            args: p.get("args").cloned().unwrap_or(Value::Null),
        }
    }
}
