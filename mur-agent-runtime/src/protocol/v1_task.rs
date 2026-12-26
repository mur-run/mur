//! A2A v1 output shape for a `Task`.
//!
//! The shared `mur_common::a2a::Task` keeps its legacy (v0.3) shape; this
//! module is the runtime-local view a v1 caller gets instead. It is a pure
//! mapping from a registry [`TaskRecord`] plus the task id, used only when
//! the request declared `WireVersion::V1`. Legacy output never goes through
//! here.

use chrono::SecondsFormat;
use mur_common::a2a::{Task, TaskState};
use serde::Serialize;
use serde_json::{Value, json};

use crate::protocol::v1_parts::{message_to_v1, part_to_v1};
use crate::task_runner::TaskRecord;

/// A v1 `Task`: `id`, `contextId`, `status { state, timestamp }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct V1Task {
    pub id: String,
    pub context_id: String,
    pub status: V1TaskStatus,
}

/// A v1 `TaskStatus`. `timestamp` is RFC 3339 in UTC, millisecond precision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct V1TaskStatus {
    pub state: &'static str,
    pub timestamp: String,
}

/// The v1 `TASK_STATE_*` name for a state. The match is exhaustive on
/// purpose: a new `TaskState` variant must get a v1 name before it compiles.
/// v1 spells it `CANCELED`, one L, unlike the enum.
pub fn v1_state_name(state: &TaskState) -> &'static str {
    match state {
        TaskState::Submitted => "TASK_STATE_SUBMITTED",
        TaskState::Working => "TASK_STATE_WORKING",
        TaskState::Completed => "TASK_STATE_COMPLETED",
        TaskState::Failed => "TASK_STATE_FAILED",
        TaskState::Cancelled => "TASK_STATE_CANCELED",
        TaskState::InputRequired => "TASK_STATE_INPUT_REQUIRED",
        TaskState::Rejected => "TASK_STATE_REJECTED",
    }
}

/// Map a registry record to the v1 `Task` a v1 caller receives.
pub fn to_v1_task(id: &str, record: &TaskRecord) -> V1Task {
    V1Task {
        id: id.to_string(),
        context_id: record.context_id.clone(),
        status: V1TaskStatus {
            state: v1_state_name(&record.state),
            timestamp: record
                .updated_at
                .to_rfc3339_opts(SecondsFormat::Millis, true),
        },
    }
}

/// Which parts of a full v1 `Task` a caller asked for.
#[derive(Debug, Clone, Copy)]
pub struct V1TaskView {
    /// v1 `historyLength`: `None` is every message, `Some(0)` none, `Some(n)`
    /// the last `n`.
    pub history_length: Option<usize>,
    /// Whether `artifacts` is filled. `GetTask` always; `ListTasks` only on
    /// `includeArtifacts`.
    pub artifacts: bool,
}

impl V1TaskView {
    pub const FULL: Self = Self {
        history_length: None,
        artifacts: true,
    };
}

/// Key under a v1 `Task`'s `metadata` for the legacy error, which v1 has no
/// field for beyond the state.
pub const ERROR_KEY: &str = "mur.error";

/// The full v1 `Task`: `id`, `contextId`, `status`, `history`, `artifacts`
/// and `metadata`. `contents` is the legacy `Task` the turn recorded (its
/// messages and file artifacts); `usage` the turn's spend once known.
///
/// The reply (the last agent message) is the `<id>-reply` artifact, the
/// same id a v1 stream builds it under. A file artifact is a `url` part
/// naming the local file (`file://`): every transport that serves v1 runs
/// on the same machine as the runtime.
pub fn to_v1_task_full(
    id: &str,
    record: &TaskRecord,
    contents: Option<&Task>,
    usage: Option<Value>,
    view: V1TaskView,
) -> Value {
    let mut out = serde_json::to_value(to_v1_task(id, record)).unwrap_or(Value::Null);
    let messages = contents.map(|t| t.messages.as_slice()).unwrap_or_default();
    let skip = match view.history_length {
        Some(n) => messages.len().saturating_sub(n),
        None => 0,
    };
    out["history"] = messages
        .iter()
        .enumerate()
        .skip(skip)
        .map(|(i, m)| message_to_v1(m, id, &record.context_id, i))
        .collect();
    if view.artifacts {
        out["artifacts"] = json!(artifacts_of(id, contents));
    }
    let mut meta = serde_json::Map::new();
    if let Some(u) = usage {
        meta.insert("usage".into(), u);
    }
    if let Some(err) = contents.and_then(|t| t.error.as_ref()) {
        meta.insert(
            ERROR_KEY.into(),
            serde_json::to_value(err).unwrap_or(Value::Null),
        );
    }
    if !meta.is_empty() {
        out["metadata"] = Value::Object(meta);
    }
    out
}

fn artifacts_of(id: &str, contents: Option<&Task>) -> Vec<Value> {
    let Some(t) = contents else {
        return vec![];
    };
    let mut out = vec![];
    if let Some(reply) = t.messages.iter().skip(1).rev().find(|m| m.role == "agent") {
        let parts: Vec<Value> = reply
            .parts
            .iter()
            .map(|p| part_to_v1(&serde_json::to_value(p).unwrap_or(Value::Null)))
            .collect();
        out.push(json!({ "artifactId": format!("{id}-reply"), "parts": parts }));
    }
    for (i, a) in t.artifacts.iter().flatten().enumerate() {
        let mut meta = json!({ "sizeBytes": a.size_bytes });
        if let Some(sha) = &a.sha256 {
            meta["sha256"] = json!(sha);
        }
        let name = std::path::Path::new(&a.path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned());
        let mut part = json!({ "url": format!("file://{}", a.path), "mediaType": a.mime_type });
        if let Some(n) = &name {
            part["filename"] = json!(n);
        }
        let mut art = json!({
            "artifactId": format!("{id}-file-{i}"),
            "parts": [part],
            "metadata": meta,
        });
        if let Some(n) = name {
            art["name"] = json!(n);
        }
        out.push(art);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use serde_json::json;

    fn record(state: TaskState) -> TaskRecord {
        TaskRecord {
            state,
            context_id: "ctx-1".into(),
            updated_at: Utc.with_ymd_and_hms(2026, 12, 13, 8, 30, 5).unwrap(),
            turn: 1,
        }
    }

    #[test]
    fn every_state_maps_to_its_exact_v1_name() {
        let cases = [
            (TaskState::Submitted, "TASK_STATE_SUBMITTED"),
            (TaskState::Working, "TASK_STATE_WORKING"),
            (TaskState::Completed, "TASK_STATE_COMPLETED"),
            (TaskState::Failed, "TASK_STATE_FAILED"),
            (TaskState::Cancelled, "TASK_STATE_CANCELED"),
            (TaskState::InputRequired, "TASK_STATE_INPUT_REQUIRED"),
            (TaskState::Rejected, "TASK_STATE_REJECTED"),
        ];
        for (state, want) in cases {
            let got = to_v1_task("t-1", &record(state.clone()));
            assert_eq!(got.status.state, want, "{state:?}");
        }
    }

    #[test]
    fn cancelled_is_spelled_with_one_l() {
        let name = v1_state_name(&TaskState::Cancelled);
        assert_eq!(name, "TASK_STATE_CANCELED");
        assert!(!name.contains("CANCELLED"));
    }

    #[test]
    fn serialises_to_the_v1_json_shape() {
        let v = serde_json::to_value(to_v1_task("t-1", &record(TaskState::Working))).unwrap();
        assert_eq!(
            v,
            json!({
                "id": "t-1",
                "contextId": "ctx-1",
                "status": {
                    "state": "TASK_STATE_WORKING",
                    "timestamp": "2026-12-13T08:30:05.000Z"
                }
            })
        );
    }

    #[test]
    fn legacy_state_serialisation_is_unchanged() {
        // The v1 names live only in this layer; the enum still emits lowercase.
        assert_eq!(
            serde_json::to_value(TaskState::Cancelled).unwrap(),
            json!("cancelled")
        );
    }
}

#[cfg(test)]
#[path = "v1_task_full_tests.rs"]
mod full_tests;
