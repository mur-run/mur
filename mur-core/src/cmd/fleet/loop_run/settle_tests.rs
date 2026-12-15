//! #2845: a settled job whose save fails is reported, and the rest of the
//! iteration-exit bookkeeping (the progress file) still runs. The warning is
//! what proves the save was attempted: without it this test could not tell a
//! failed save from no save at all.

use std::sync::Mutex;

use super::guarded_steps::{JobExit, settle_iteration_exit};
use crate::cmd::fleet::progress::{self, RunProgress};
use crate::cmd::fleet::save_warn::{SAVE_FAILED_EVENT, capture_warnings};
use mur_common::fleet::{Job, JobStatus};

fn progress_record() -> RunProgress {
    RunProgress {
        schema_version: 1,
        run_id: "r1".into(),
        question: "q".into(),
        started_at: "2026-01-01T00:00:00Z".into(),
        finished_at: None,
        outcome: None,
        iteration: 1,
        model: None,
        budget_usd: None,
        spend_usd: 0.0,
        billable: None,
        steps: Vec::new(),
        artifact_path: None,
        error: None,
        paused_at: None,
    }
}

fn running_job() -> Job {
    Job {
        id: "abcd1234-settle".into(),
        text: "t".into(),
        source: "cli".into(),
        status: JobStatus::Running,
        created_at: "2026-01-01T00:00:00Z".into(),
        started_at: Some("2026-01-01T00:00:00Z".into()),
        finished_at: None,
        run_id: None,
        result: None,
        error: None,
        spent_usd: None,
    }
}

#[test]
fn a_failed_job_save_does_not_stop_the_settle_bookkeeping() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    // A file where the jobs directory must go makes every job save fail,
    // while the progress file beside it stays writable.
    let jobs = crate::cmd::fleet::jobs::jobs_dir(home, "dev");
    std::fs::create_dir_all(jobs.parent().unwrap()).unwrap();
    std::fs::write(&jobs, b"not a directory").unwrap();

    let mut job = running_job();
    let progress_state = Mutex::new(progress_record());
    let (job_saved, events) = capture_warnings(|| {
        settle_iteration_exit(
            home,
            "dev",
            "run-7",
            Some(&mut job),
            JobExit::Finished(JobStatus::Canceled, "canceled by operator".into()),
            1.25,
            &progress_state,
        )
    });

    // The save was attempted, failed, and was reported for this job ...
    assert!(!job_saved, "settle must report the failed job save");
    assert_eq!(events.matches(SAVE_FAILED_EVENT).count(), 1, "{events}");
    assert!(events.contains("job_id=abcd1234-settle"), "{events}");
    assert!(events.contains("status=Canceled"), "{events}");

    // ... the in-memory job was still settled ...
    assert_eq!(job.status, JobStatus::Canceled);
    assert_eq!(job.run_id.as_deref(), Some("run-7"));
    // ... nothing reached disk for it ...
    assert!(jobs.is_file(), "jobs path must still be the blocking file");
    // ... and the progress save after it still ran with the new spend.
    let (saved, _) = progress::load(home, "dev").expect("progress saved after the failed job save");
    assert_eq!(saved.spend_usd, 1.25);
}
