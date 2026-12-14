//! PR #2823 review, round 3: recovery replays the recorded outcome, never
//! infers one from the request; the claim-time sweep judges a snapshot; a
//! paused job's request survives a claim.
//!
//! Save failures are injected by making the jobs directory read-only (the
//! pending records live beside it, so they stay writable). Unix-only.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use mur_common::fleet::{Fleet, Job, JobStatus};

use super::*;
use crate::cmd::fleet::loop_run::checkpoint::{self, CHECKPOINT_SCHEMA, Checkpoint};

const RUN: &str = "recovery-run";
const REFUSED: &str = "member refused the cancel";
const STOPPED: &str = "stopped by `mur fleet stop`";

fn home() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let fleet: Fleet = serde_yaml::from_str(
        "name: dev\ngoal: g\nmembers: [pm]\nchannel_id: fleet-dev\nprocedure: []\n",
    )
    .unwrap();
    store::save_fleet(tmp.path(), &fleet).unwrap();
    tmp
}

fn running(home: &Path, text: &str) -> Job {
    let mut job = jobs::enqueue_job(home, "dev", text, "cli").unwrap();
    job.status = JobStatus::Running;
    job.started_at = Some(chrono::Utc::now().to_rfc3339());
    jobs::save_job(home, "dev", &job).unwrap();
    job
}

fn finished(job: &Job, status: JobStatus, error: &str) -> Job {
    let mut j = job.clone();
    j.status = status;
    j.error = Some(error.to_string());
    j.finished_at = Some(chrono::Utc::now().to_rfc3339());
    j
}

fn on_disk(home: &Path, id: &str) -> Job {
    jobs::list_jobs_raw(home, "dev")
        .unwrap()
        .into_iter()
        .find(|j| j.id == id)
        .expect("job exists")
}

fn jobs_writable(home: &Path, writable: bool) {
    let mode = if writable { 0o755 } else { 0o555 };
    std::fs::set_permissions(
        jobs::jobs_dir(home, "dev"),
        std::fs::Permissions::from_mode(mode),
    )
    .unwrap();
}

fn has_pending(home: &Path, id: &str) -> bool {
    pending_path(home, "dev", id).exists()
}

/// The loop decided `outcome` but could not save it. Recovery must replay
/// exactly that, not relabel it as an operator cancel.
fn replays_after_a_failed_save(status: JobStatus, error: &str) {
    let tmp = home();
    let h = tmp.path();
    let job = running(h, "j");
    control::request_cancel(h, "dev", &job.id).unwrap();

    jobs_writable(h, false);
    assert!(!save_outcome(h, "dev", &finished(&job, status, error)));
    // A second failure (the next run's recovery) keeps record and request,
    // and is an error: the caller must not claim past it.
    assert!(recover(h, "dev").is_err());
    jobs_writable(h, true);
    assert_eq!(on_disk(h, &job.id).status, JobStatus::Running);
    assert!(has_pending(h, &job.id), "the decided outcome is on record");
    assert!(control::is_cancel_for(h, "dev", &job.id));

    recover(h, "dev").unwrap();
    let j = on_disk(h, &job.id);
    assert_eq!(j.status, status);
    assert_eq!(j.error.as_deref(), Some(error));
    assert!(!has_pending(h, &job.id));
    assert!(!control::is_cancel_for(h, "dev", &job.id));
}

#[test]
fn a_refused_cancel_whose_save_failed_is_replayed_failed_not_canceled() {
    replays_after_a_failed_save(JobStatus::Failed, REFUSED);
}

#[test]
fn a_stop_that_outranked_a_cancel_is_replayed_as_the_stop() {
    replays_after_a_failed_save(JobStatus::Canceled, STOPPED);
}

#[test]
fn an_honoured_cancel_whose_save_failed_is_replayed_canceled() {
    replays_after_a_failed_save(JobStatus::Canceled, super::super::cancel::CANCEL_JOB_ERROR);
}

/// A crash before the loop decided: a request, no record. Nobody knows the
/// member stopped, so the job is NOT reported as a clean cancel.
#[test]
fn a_request_without_a_recorded_outcome_ends_the_job_failed() {
    let tmp = home();
    let h = tmp.path();
    let job = running(h, "j");
    control::request_cancel(h, "dev", &job.id).unwrap();

    recover(h, "dev").unwrap();
    let j = on_disk(h, &job.id);
    assert_eq!(j.status, JobStatus::Failed);
    assert_eq!(j.error.as_deref(), Some(UNRECORDED_ERROR));
    assert!(!control::is_cancel_for(h, "dev", &job.id));
}

/// A crash after the job file was saved but before its record was dropped:
/// the job file wins and the stale record goes.
#[test]
fn a_record_for_an_already_saved_job_is_dropped_not_replayed() {
    let tmp = home();
    let h = tmp.path();
    let job = running(h, "j");
    control::request_cancel(h, "dev", &job.id).unwrap();
    write_pending(h, "dev", &finished(&job, JobStatus::Failed, REFUSED)).unwrap();
    jobs::save_job(h, "dev", &finished(&job, JobStatus::Done, "")).unwrap();

    recover(h, "dev").unwrap();
    assert_eq!(on_disk(h, &job.id).status, JobStatus::Done);
    assert!(!has_pending(h, &job.id));
}

/// P1-2: a request that lands after recovery listed (so recovery never saw
/// it) must survive the claim-time sweep. The sweep judges its own listing
/// against the jobs, and this job is still running.
#[test]
fn a_request_written_between_recovery_and_the_sweep_survives() {
    let tmp = home();
    let h = tmp.path();
    let job = running(h, "j");
    recover(h, "dev").unwrap();
    control::request_cancel(h, "dev", &job.id).unwrap();
    sweep_settled(h, "dev");
    assert!(control::is_cancel_for(h, "dev", &job.id));
}

/// The sweep's own window: a request written after its listing is not in
/// `listed`, so it is never removed, whatever `moot` would say.
#[test]
fn a_request_written_after_the_sweep_listed_is_never_removed() {
    let tmp = home();
    let h = tmp.path();
    control::request_cancel(h, "dev", "job-old").unwrap();
    let listed = control::cancel_requests(h, "dev").unwrap();
    let removed = control::clear_listed_cancels(h, "dev", &listed, |id| {
        // Lands mid-sweep, after the listing.
        control::request_cancel(h, "dev", "job-new").unwrap();
        id == "job-old"
    })
    .unwrap();
    assert_eq!(removed, 1);
    assert!(!control::is_cancel_for(h, "dev", "job-old"));
    assert!(control::is_cancel_for(h, "dev", "job-new"));
}

/// P1-2, sweep order: a job enqueued and canceled after the sweep read the
/// jobs is absent from that snapshot, so it looks nonexistent. Its request
/// survives only because the requests were listed before the jobs; a sweep
/// that re-lists the requests at removal time would delete it.
#[test]
fn a_request_for_a_job_enqueued_after_the_jobs_snapshot_survives_the_sweep() {
    let tmp = home();
    let h = tmp.path();
    control::request_cancel(h, "dev", "job-long-gone").unwrap();
    let mut late = None;
    sweep_settled_with(h, "dev", || {
        let job = jobs::enqueue_job(h, "dev", "late", "cli").unwrap();
        control::request_cancel(h, "dev", &job.id).unwrap();
        late = Some(job.id);
    });
    let late = late.expect("seam ran");
    assert!(
        control::is_cancel_for(h, "dev", &late),
        "request for the late job kept"
    );
    assert!(
        !control::is_cancel_for(h, "dev", "job-long-gone"),
        "moot request swept"
    );
}

/// P1-3: a paused job with a cancel request and another job queued. The
/// claim neither ends the paused job nor drops its request.
#[test]
fn a_paused_jobs_request_survives_a_claim_of_another_job() {
    let tmp = home();
    let h = tmp.path();
    let paused = running(h, "paused");
    let queued = jobs::enqueue_job(h, "dev", "next", "cli").unwrap();
    std::fs::write(
        control::paused_path(h, "dev"),
        format!("run_id: {RUN}\nrequested_at: t\n"),
    )
    .unwrap();
    checkpoint::save(h, &paused_checkpoint(&paused.id)).unwrap();
    control::request_cancel(h, "dev", &paused.id).unwrap();
    control::request_cancel(h, "dev", "job-long-gone").unwrap();

    let (_, claimed) = super::super::iteration_goal(h, "dev", "standing").unwrap();
    assert_eq!(claimed.unwrap().id, queued.id);
    assert_eq!(on_disk(h, &paused.id).status, JobStatus::Running);
    assert!(control::is_cancel_for(h, "dev", &paused.id));
    assert!(
        !control::is_cancel_for(h, "dev", "job-long-gone"),
        "moot request swept"
    );
}

/// Recovery runs whether or not anything is queued.
#[test]
fn recovery_runs_with_an_empty_queue() {
    let tmp = home();
    let h = tmp.path();
    let job = running(h, "j");
    control::request_cancel(h, "dev", &job.id).unwrap();
    write_pending(h, "dev", &finished(&job, JobStatus::Failed, REFUSED)).unwrap();

    let (goal, claimed) = super::super::iteration_goal(h, "dev", "standing").unwrap();
    assert_eq!((goal.as_str(), claimed.is_none()), ("standing", true));
    assert_eq!(on_disk(h, &job.id).status, JobStatus::Failed);
}

/// A save with no cancel request writes no record.
#[test]
fn an_outcome_without_a_request_leaves_no_record() {
    let tmp = home();
    let h = tmp.path();
    let job = running(h, "j");
    assert!(save_outcome(h, "dev", &finished(&job, JobStatus::Done, "")));
    assert!(!pending_dir(h, "dev").exists());
}

fn paused_checkpoint(job_id: &str) -> Checkpoint {
    Checkpoint {
        schema: CHECKPOINT_SCHEMA,
        run_id: RUN.into(),
        iteration_run_id: format!("{RUN}-0"),
        fleet: "dev".into(),
        iteration: 0,
        spent_usd: 0.0,
        active_elapsed_ms: 0,
        stuck_elapsed_ms: 0,
        start_seq: 0,
        job_id: Some(job_id.into()),
        goal_override: None,
        deadline_ms: 600_000,
        stuck_ms: None,
        cost_usd: None,
        hitl_unanswered: "defer".into(),
        target_cwd: None,
        procedure: vec![],
        paused_at: "2026-10-22T00:00:00Z".into(),
        binary_version: "test".into(),
    }
}

/// Full-pass review P1-1: a refused cancel whose outcome cannot be saved,
/// with another job queued behind it. While the save keeps failing, the
/// claim must fail too: the next job stays `Queued`, the old one `Running`
/// with its record and request. Once storage recovers, the old job settles
/// first and only then is the next one claimed.
#[test]
fn a_recovery_that_cannot_save_blocks_the_next_claim() {
    let tmp = home();
    let h = tmp.path();
    let stuck = running(h, "stuck");
    let queued = jobs::enqueue_job(h, "dev", "next", "cli").unwrap();
    control::request_cancel(h, "dev", &stuck.id).unwrap();
    write_pending(h, "dev", &finished(&stuck, JobStatus::Failed, REFUSED)).unwrap();

    // Only the stuck job's save fails: a directory squats on its temp file.
    // A read-only jobs dir would fail the claim's own save too, and pass
    // this test even with the recovery error swallowed.
    let squat = jobs::jobs_dir(h, "dev").join(format!("{}.yaml.tmp", stuck.id));
    std::fs::create_dir(&squat).unwrap();
    let claim = super::super::iteration_goal(h, "dev", "standing");
    std::fs::remove_dir(&squat).unwrap();
    assert!(claim.is_err(), "no claim past an unsaved outcome");
    assert_eq!(on_disk(h, &queued.id).status, JobStatus::Queued);
    assert_eq!(on_disk(h, &stuck.id).status, JobStatus::Running);
    assert!(has_pending(h, &stuck.id));
    assert!(control::is_cancel_for(h, "dev", &stuck.id));

    let (_, claimed) = super::super::iteration_goal(h, "dev", "standing").unwrap();
    assert_eq!(claimed.unwrap().id, queued.id);
    let j = on_disk(h, &stuck.id);
    assert_eq!(
        (j.status, j.error.as_deref()),
        (JobStatus::Failed, Some(REFUSED))
    );
    assert!(!control::is_cancel_for(h, "dev", &stuck.id));
}
