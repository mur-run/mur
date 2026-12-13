//! Channel record of a cancelled job (running-job cancel design §5).
//!
//! A `Note` whose payload sits under its OWN top-level key, `fleet_job`, not
//! under `fleet_run`. `rebuild.rs::event_state` and `resume.rs` both match
//! `FleetRunPayload` exhaustively, so a new variant there would force a
//! run-state mapping nobody designed; a separate key classifies as
//! `NotFleetRun` for both and needs no edit to either. Like the pause notes it
//! is not a `StateChange`, so `channel_terminal_status` ignores it.
//!
//! The note is a record for timelines and audit. Nothing reads it for control;
//! losing it loses only the label.

use serde::{Deserialize, Serialize};

/// The top-level key inside `Note.payload` that marks a fleet-job event.
pub const FLEET_JOB_PAYLOAD_KEY: &str = "fleet_job";
/// Schema version stamped on every payload.
pub const FLEET_JOB_SCHEMA_VERSION: u32 = 1;

/// Who asked for the cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelReason {
    /// `mur fleet cancel` / murmur `/cancel`.
    Operator,
}

/// One job-level event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FleetJobPayload {
    JobCanceled {
        job_id: String,
        /// The outer run id.
        run_id: String,
        iteration_run_id: String,
        iteration: u32,
        /// What the cancelled iteration alone burned, not the run's total
        /// (the run total is in the progress file and the run record).
        spent_usd: f64,
        reason: CancelReason,
    },
}

/// The versioned wrapper stored under [`FLEET_JOB_PAYLOAD_KEY`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FleetJobEnvelope {
    pub v: u32,
    #[serde(flatten)]
    pub payload: FleetJobPayload,
}

impl FleetJobPayload {
    /// The full `Note.payload` for this event.
    pub fn to_note_payload(&self) -> serde_json::Value {
        let env = FleetJobEnvelope {
            v: FLEET_JOB_SCHEMA_VERSION,
            payload: self.clone(),
        };
        serde_json::json!({ FLEET_JOB_PAYLOAD_KEY: env })
    }

    /// Dedup key, so a retried write records the event once.
    pub fn idempotency_key(&self) -> String {
        match self {
            Self::JobCanceled { job_id, .. } => format!("job_canceled:{job_id}"),
        }
    }
}

/// What a `Note`'s payload is, as far as fleet-job events go.
#[derive(Debug, Clone, PartialEq)]
pub enum JobNoteClassification {
    /// No `"fleet_job"` key: some other note.
    NotFleetJob,
    FleetJob(FleetJobEnvelope),
    /// Has the key but is unreadable (damage, or a newer schema).
    Malformed,
}

pub fn classify_job_note(payload: &serde_json::Value) -> JobNoteClassification {
    let Some(inner) = payload.get(FLEET_JOB_PAYLOAD_KEY) else {
        return JobNoteClassification::NotFleetJob;
    };
    match serde_json::from_value::<FleetJobEnvelope>(inner.clone()) {
        Ok(env) if env.v == FLEET_JOB_SCHEMA_VERSION => JobNoteClassification::FleetJob(env),
        _ => JobNoteClassification::Malformed,
    }
}

#[cfg(test)]
mod tests {
    use super::super::pause_events::{self, NoteClassification};
    use super::*;

    fn canceled() -> FleetJobPayload {
        FleetJobPayload::JobCanceled {
            job_id: "job-1".into(),
            run_id: "r".into(),
            iteration_run_id: "r-3".into(),
            iteration: 3,
            spent_usd: 1.84,
            reason: CancelReason::Operator,
        }
    }

    #[test]
    fn job_canceled_round_trips_through_a_note_payload() {
        let note = canceled().to_note_payload();
        assert_eq!(note["fleet_job"]["v"], 1);
        assert_eq!(note["fleet_job"]["type"], "job_canceled");
        assert_eq!(note["fleet_job"]["reason"], "operator");
        match classify_job_note(&note) {
            JobNoteClassification::FleetJob(env) => assert_eq!(env.payload, canceled()),
            other => panic!("expected FleetJob, got {other:?}"),
        }
        assert_eq!(canceled().idempotency_key(), "job_canceled:job-1");
    }

    #[test]
    fn the_fleet_run_classifier_ignores_a_job_note() {
        // `resume.rs` and `rebuild.rs` fold over `classify_note_payload`; a job
        // note must be invisible to them, not `Malformed`.
        assert_eq!(
            pause_events::classify_note_payload(&canceled().to_note_payload()),
            NoteClassification::NotFleetRun
        );
    }

    #[test]
    fn an_unreadable_or_newer_job_note_is_malformed_not_ignored() {
        assert_eq!(
            classify_job_note(
                &serde_json::json!({ "fleet_job": { "v": 2, "type": "job_canceled" } })
            ),
            JobNoteClassification::Malformed
        );
        assert_eq!(
            classify_job_note(&serde_json::json!({ "text": "hi" })),
            JobNoteClassification::NotFleetJob
        );
    }
}
