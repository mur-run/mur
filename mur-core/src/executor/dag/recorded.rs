//! What a run already recorded for a step on its channel, and how a step
//! records its own result (#2954).
//!
//! Every finished step — command or delegation — leaves one `ToolResult`
//! carrying its `run_id` and `step_id`. The resume cursor skips a step whose
//! latest such row succeeded and hands that output to its dependents; a step
//! named in `--rerun` ignores the cursor and runs again under a fresh rerun
//! generation, so its keys never collide with the attempt it replaces and the
//! original events stay as they were.

use super::*;
use mur_common::channel::{ChannelActor, ChannelEvent, EventKind};

/// Identity of one result row: which run, which step, which rerun generation
/// (0 = the original dispatch), and for a delegation the member's task id —
/// the key to its full reply on the channel.
pub(super) struct ResultRow<'a> {
    pub(super) sid: &'a str,
    pub(super) run_id: &'a str,
    pub(super) rerun: u32,
    pub(super) child_task_id: Option<&'a str>,
}

/// Append the step's `ToolResult` under `key`. Best-effort, like every other
/// channel write of the executor: bookkeeping never fails the step.
pub(super) fn append_result(
    mur_home: &Path,
    cid: &str,
    key: String,
    row: &ResultRow<'_>,
    result: &StepResult,
) {
    let (excerpt, truncated) = output_excerpt(&result.output_text);
    let mut payload = serde_json::json!({
        "step_id": row.sid,
        "exit_code": result.exit_code,
        "success": result.success,
        "output": excerpt,
        "truncated": truncated,
    });
    if !row.run_id.is_empty() {
        payload["run_id"] = row.run_id.into();
    }
    if row.rerun > 0 {
        payload["rerun"] = row.rerun.into();
    }
    if let Some(ct) = row.child_task_id {
        payload["child_task_id"] = ct.into();
    }
    let _ = ChannelService::open(mur_home).and_then(|svc| {
        crate::channel_writer::append_as_writer(
            &svc,
            mur_home,
            cid,
            crate::channel_writer::Authorship::system(),
            EventKind::ToolResult,
            payload,
            Some(key),
        )
    });
}

fn of_step(e: &ChannelEvent, run_id: &str, sid: &str) -> bool {
    e.kind == EventKind::ToolResult
        && !run_id.is_empty()
        && e.payload.get("run_id").and_then(|v| v.as_str()) == Some(run_id)
        && e.payload.get("step_id").and_then(|v| v.as_str()) == Some(sid)
}

/// The latest successful `ToolResult` of `sid` in this run. Rows written
/// before results carried a `run_id` are matched by the original attempt's
/// deterministic key, `legacy_key`.
pub(super) fn find_completed<'e>(
    events: &'e [ChannelEvent],
    legacy_key: &str,
    run_id: &str,
    sid: &str,
) -> Option<&'e ChannelEvent> {
    events.iter().rev().find(|e| {
        e.kind == EventKind::ToolResult
            && e.payload.get("success").and_then(|v| v.as_bool()) == Some(true)
            && (e.idempotency_key.as_deref() == Some(legacy_key) || of_step(e, run_id, sid))
    })
}

/// The output a completed step hands on, and a warning when that output may
/// not be what dependents need. A delegation's full reply is the member's own
/// signed `Message`, found by its task id; without one, the `ToolResult`
/// excerpt is all there is.
pub(super) fn completed_output(
    events: &[ChannelEvent],
    done: &ChannelEvent,
    sid: &str,
) -> (String, Option<String>) {
    if let Some(ct) = done.payload.get("child_task_id").and_then(|v| v.as_str())
        && let Some(text) = events.iter().rev().find_map(|e| {
            let reply = e.kind == EventKind::Message
                && matches!(e.actor, ChannelActor::Agent { .. })
                && e.payload.get("task_id").and_then(|v| v.as_str()) == Some(ct);
            reply.then(|| e.payload.get("text").and_then(|v| v.as_str()))?
        })
    {
        return (text.to_string(), None);
    }
    let (text, _) = recorded_output(&done.payload);
    (text, recorded_output_warning(sid, &done.payload))
}

/// The rerun generation a `--rerun` of `sid` runs under: one past every
/// generation this run already recorded for it.
pub(super) fn next_rerun(events: &[ChannelEvent], run_id: &str, sid: &str) -> u32 {
    events
        .iter()
        .filter(|e| of_step(e, run_id, sid))
        .filter_map(|e| e.payload.get("rerun").and_then(|v| v.as_u64()))
        .max()
        .map_or(1, |g| u32::try_from(g).unwrap_or(u32::MAX - 1) + 1)
}

/// The output a recorded `ToolResult` carries, and whether it is only an
/// excerpt. Rows written before the `truncated` flag existed are judged by
/// shape: a full-length excerpt ending in the truncation mark.
pub(super) fn recorded_output(payload: &serde_json::Value) -> (String, bool) {
    let text = payload
        .get("output")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let truncated = match payload.get("truncated").and_then(|v| v.as_bool()) {
        Some(flag) => flag,
        None => text.ends_with('…') && text.chars().count() > CHANNEL_EXCERPT_MAX_CHARS,
    };
    (text, truncated)
}

/// The excerpt of `text` a `ToolResult` records, and whether it is cut short.
pub(super) fn output_excerpt(text: &str) -> (String, bool) {
    (
        truncate_chars(text, CHANNEL_EXCERPT_MAX_CHARS),
        text.chars().nth(CHANNEL_EXCERPT_MAX_CHARS).is_some(),
    )
}

/// Why a recorded output handed to dependents may not be what they need. A
/// row with no `output` string would otherwise pass an empty string on
/// silently — the very bug #2954 fixed, minus the symptom.
pub(super) fn recorded_output_warning(sid: &str, payload: &serde_json::Value) -> Option<String> {
    if !payload.get("output").is_some_and(|v| v.is_string()) {
        return Some(format!(
            "step {sid}: its recorded result carries no output text; dependents get none"
        ));
    }
    recorded_output(payload).1.then(|| {
        format!(
            "step {sid}: only a {CHANNEL_EXCERPT_MAX_CHARS}-char excerpt of its output was \
             recorded; dependents get the excerpt, not the full output"
        )
    })
}
