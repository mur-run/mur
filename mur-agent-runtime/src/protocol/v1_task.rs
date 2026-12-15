//! A2A v1 output shape for a `Task`.
//!
//! The shared `mur_common::a2a::Task` keeps its legacy (v0.3) shape; this
//! module is the runtime-local view a v1 caller gets instead. It is a pure
//! mapping from a registry [`TaskRecord`] plus the task id, used only when
//! the request declared `WireVersion::V1`. Legacy output never goes through
//! here.

use chrono::SecondsFormat;
use mur_common::a2a::TaskState;
use serde::Serialize;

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
