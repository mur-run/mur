//! #3377: a guard can stop the loop before the resumed iteration starts.

use super::tests::{RUN, paused_home};
use super::*;
use mur_common::fleet::JobStatus;

async fn resume_to_guard(expected: LoopStop, with_job: bool) {
    use crate::cmd::fleet::{jobs, status};
    use crate::run_status::{SIDECAR_SCHEMA, Sidecar, State, store as runs};

    let home = paused_home(None);
    let h = home.path();
    crate::channel_writer::plant_writer_identity(h);
    mur_channel::ChannelService::open(h)
        .unwrap()
        .create_for_fleet(
            "dev",
            "mur",
            &["pm".to_string()],
            mur_channel::service::ChannelOwner::Legacy,
        )
        .unwrap();
    let mut held = checkpoint::load(h, "dev", RUN).unwrap().unwrap();
    let mut rec = runs::load_in_fleet(h, "dev", RUN).unwrap().unwrap();
    rec.run_id = held.iteration_run_id.clone();
    runs::save(h, &rec).unwrap();
    let sidecar = Sidecar {
        schema: SIDECAR_SCHEMA,
        channel_id: "fleet-dev".into(),
        kind: rec.kind,
        first_seq: 0,
    };
    runs::save_sidecar(h, &rec.run_id, &sidecar).unwrap();
    if with_job {
        let mut job = jobs::enqueue_job(h, "dev", "held", "cli").unwrap();
        job.status = JobStatus::Running;
        job.run_id = Some(rec.run_id.clone());
        jobs::save_job(h, "dev", &job).unwrap();
        held.job_id = Some(job.id);
    }
    match expected {
        // Already spent 1.50 over two iterations. The next would cost 0.75.
        LoopStop::Budget => held.cost_usd = Some(2.0),
        LoopStop::Deadline => held.deadline_ms = held.active_elapsed_ms,
        LoopStop::Stopped => {
            let path = h.to_owned();
            COMMIT_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    control::cmd_fleet_stop(&path, "dev").unwrap()
                }));
            });
        }
        _ => unreachable!(),
    }
    checkpoint::save(h, &held).unwrap();
    let from = resume_from(&admit(h, "dev").unwrap(), None, false).unwrap();
    let result = super::super::run_guarded_from(h, "dev", None, None, Some(from))
        .await
        .unwrap();
    assert_eq!(result, (expected, held.iteration, held.spent_usd));
    assert!(checkpoint::load(h, "dev", RUN).unwrap().is_none());
    if with_job {
        let job = jobs::list_jobs_raw(h, "dev").unwrap().remove(0);
        assert_eq!(job.status, JobStatus::Canceled);
        assert_eq!(job.run_id.as_ref(), Some(&rec.run_id));
        assert!(job.finished_at.is_some());
        assert!(
            job.error
                .unwrap()
                .contains(super::super::outcome_label(expected))
        );
    }
    let state = if expected == LoopStop::Stopped {
        State::Stopped
    } else {
        State::Failed
    };
    assert_eq!(
        runs::load_in_fleet(h, "dev", &rec.run_id)
            .unwrap()
            .unwrap()
            .state,
        state
    );
    for id in [RUN, rec.run_id.as_str()] {
        assert_eq!(
            crate::run_status::rebuild::run_tail_state(h, &sidecar, id).unwrap(),
            Some(state)
        );
    }
    let mut out = Vec::new();
    status::cmd_fleet_status(h, "dev", &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains(&rec.run_id) && !text.contains("state     paused"),
        "{text}"
    );
}

#[tokio::test]
async fn resumed_before_reentry_budget() {
    resume_to_guard(LoopStop::Budget, true).await;
}

#[tokio::test]
async fn resumed_before_reentry_deadline() {
    resume_to_guard(LoopStop::Deadline, true).await;
}

#[tokio::test]
async fn resumed_before_reentry_stop() {
    resume_to_guard(LoopStop::Stopped, true).await;
}

#[tokio::test]
async fn resumed_before_reentry_standing_goal() {
    resume_to_guard(LoopStop::Deadline, false).await;
}
