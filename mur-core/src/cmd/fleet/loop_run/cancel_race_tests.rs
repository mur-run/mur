//! Running-job cancel races the PR #2823 review asked to pin down: a cancel
//! that lands beside the cost cap, a cancel naming another job that appears
//! mid-run, the `job_canceled` spend figure on a later iteration, and the
//! order of "save the outcome" and "drop the request" when the save fails.
//!
//! A child of `cancel_tests`, so it shares that file's socket fixture.

use super::*;

/// A cancel requested while the member's turn is in flight, on a fleet whose
/// cost cap that same turn exhausts. Both are pending when the executor
/// decides, so Cancel wins (design precedence: Stop, Cancel, Limit, Pause):
/// the job is `Canceled` with the cancel wording, the note carries this
/// iteration's spend, and the next loop top ends the run on the cap instead
/// of claiming the next job.
#[tokio::test]
async fn a_cancel_beside_a_spent_cap_cancels_the_job_and_the_cap_ends_the_run() {
    if !sockets_enabled() {
        return;
    }
    let _env = quiet_env();
    let first_id = Arc::new(std::sync::Mutex::new(String::new()));
    let id_for_member = first_id.clone();
    let (_tmp, home, _turns) = fixture_with(
        move |n, home| {
            if n == 0 {
                let id = id_for_member.lock().unwrap().clone();
                control::request_cancel(home, "dev", &id).unwrap();
            }
        },
        |_| true,
        Member {
            turn0_tokens: 10_000,
            two_steps: true,
            ..Member::default()
        },
    );
    let first = jobs::enqueue_job(&home, "dev", "first", "cli").unwrap();
    let second = jobs::enqueue_job(&home, "dev", "second", "cli").unwrap();
    *first_id.lock().unwrap() = first.id.clone();

    let (stop, iterations, spent) = run_guarded(
        &home,
        "dev",
        None,
        None,
        Some(0.000_001),
        Some(RUN.into()),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(stop, LoopStop::Budget, "the spent cap ends the run next");
    assert_eq!(iterations, 1);
    let c = job(&home, &first.id);
    assert_eq!(c.status, mur_common::fleet::JobStatus::Canceled);
    assert_eq!(c.error.as_deref(), Some(super::cancel::CANCEL_JOB_ERROR));
    assert_eq!(
        job(&home, &second.id).status,
        mur_common::fleet::JobStatus::Queued,
        "no job is claimed past the cap"
    );
    assert!(!control::canceled_path(&home, "dev", &first.id).exists());
    let notes = job_notes(&home);
    let [note] = notes.as_slice() else {
        panic!("exactly one job_canceled note, got {}", notes.len())
    };
    let super::job_events::FleetJobPayload::JobCanceled { spent_usd, .. } = &note.payload;
    assert!(*spent_usd > 0.0);
    assert_eq!(*spent_usd, spent, "one iteration: its spend is the run's");
}

/// A cancel naming ANOTHER job, written while this job's turn is in flight
/// (not before the claim, where the sweep removes it). It must not cancel
/// this job; the request stays until the next claim sweeps it.
#[tokio::test]
async fn a_cancel_for_another_job_written_mid_run_does_not_cancel_this_one() {
    if !sockets_enabled() {
        return;
    }
    let _env = quiet_env();
    let (_tmp, home, _turns) = fixture(
        |n, home| {
            if n == 0 {
                control::request_cancel(home, "dev", "job-elsewhere").unwrap();
            }
        },
        |_| true,
    );
    let only = jobs::enqueue_job(&home, "dev", "only", "cli").unwrap();

    let (stop, iterations, _) = run(&home, 3).await;
    assert_eq!(stop, LoopStop::Converged);
    assert_eq!(iterations, 1);
    assert_eq!(
        job(&home, &only.id).status,
        mur_common::fleet::JobStatus::Done
    );
    assert!(job_notes(&home).is_empty(), "nothing was cancelled");
    assert!(
        control::is_cancel_for(&home, "dev", "job-elsewhere"),
        "another job's request is not this job's to remove"
    );
}

/// `job_canceled.spent_usd` is the cancelled iteration's own spend, not the
/// run total. Iteration 1 (job A) burns tokens and does not converge;
/// iteration 2 (job B) is cancelled having spent nothing; job C converges.
#[tokio::test]
async fn a_later_cancelled_iteration_reports_its_own_spend_not_the_run_total() {
    if !sockets_enabled() {
        return;
    }
    let _env = quiet_env();
    let b_id = Arc::new(std::sync::Mutex::new(String::new()));
    let id_for_member = b_id.clone();
    let (_tmp, home, _turns) = fixture_with(
        move |n, home| {
            if n == 1 {
                let id = id_for_member.lock().unwrap().clone();
                control::request_cancel(home, "dev", &id).unwrap();
            }
        },
        |n| n >= 2,
        Member {
            turn0_tokens: 10_000,
            ..Member::default()
        },
    );
    jobs::enqueue_job(&home, "dev", "a", "cli").unwrap();
    let b = jobs::enqueue_job(&home, "dev", "b", "cli").unwrap();
    jobs::enqueue_job(&home, "dev", "c", "cli").unwrap();
    *b_id.lock().unwrap() = b.id.clone();

    let (stop, iterations, spent) = run(&home, 5).await;
    assert_eq!(stop, LoopStop::Converged);
    assert_eq!(iterations, 3);
    assert_eq!(
        job(&home, &b.id).status,
        mur_common::fleet::JobStatus::Canceled
    );
    let notes = job_notes(&home);
    let [note] = notes.as_slice() else {
        panic!("exactly one job_canceled note, got {}", notes.len())
    };
    let super::job_events::FleetJobPayload::JobCanceled {
        spent_usd,
        iteration,
        ..
    } = &note.payload;
    assert_eq!(*iteration, 2);
    assert!(spent > 0.0, "job A's turn was billed to the run");
    assert_eq!(
        *spent_usd, 0.0,
        "job B's iteration spent nothing; the run total ({spent}) is not its figure"
    );
}

/// Fault injection for the save-then-clear order: the job file cannot be
/// written, so the cancel request must survive (a restart still acts on it
/// while the job reads `Running`). Once the save succeeds, the request goes.
#[test]
fn a_failed_job_save_keeps_the_cancel_request() {
    // The fixture's member is never called: no socket gate needed.
    let (_tmp, home, _turns) = fixture(|_, _| {}, |_| false);
    let home = home.as_path();
    let fleet = crate::cmd::fleet::store::load_fleet(home, "dev").unwrap();
    let svc = mur_channel::ChannelService::open(home).unwrap();
    jobs::enqueue_job(home, "dev", "only", "cli").unwrap();
    let (_, claimed) = iteration_goal(home, "dev", "standing").unwrap();
    let mut claimed = claimed.expect("claimed");

    let (sig, latch) = control::halt_signal(
        home,
        "dev",
        control::HaltScope {
            run_id: RUN,
            job_id: Some(&claimed.id),
            pausable: false,
            inner: None,
        },
    );
    control::request_cancel(home, "dev", &claimed.id).unwrap();
    assert!(sig().is_some());
    assert!(latch.is_set());

    // Make the jobs directory unwritable by putting a file where it lives.
    let dir = jobs::jobs_dir(home, "dev");
    let aside = home.join("jobs-aside");
    std::fs::rename(&dir, &aside).unwrap();
    std::fs::write(&dir, b"not a directory").unwrap();

    let progress = Mutex::new(test_progress());
    let c = super::cancel::CancelledIteration {
        mur_home: home,
        fleet: &fleet,
        svc: &svc,
        run_id: RUN,
        iteration_run_id: "cancel-run-0",
        iteration: 1,
        spent: 0.0,
        iteration_cost: 0.0,
    };
    super::cancel::record_cancel(&c, &latch, Some(&mut claimed.clone()), &progress);
    assert!(
        control::is_cancel_for(home, "dev", &claimed.id),
        "the outcome is not on disk, so the request is kept"
    );

    std::fs::remove_file(&dir).unwrap();
    std::fs::rename(&aside, &dir).unwrap();
    assert_eq!(
        job(home, &claimed.id).status,
        mur_common::fleet::JobStatus::Running,
        "what a restart sees: still running, request still there"
    );
    super::cancel::record_cancel(&c, &latch, Some(&mut claimed), &progress);
    assert_eq!(
        job(home, &claimed.id).status,
        mur_common::fleet::JobStatus::Canceled
    );
    assert!(!control::canceled_path(home, "dev", &claimed.id).exists());
}

fn test_progress() -> RunProgress {
    RunProgress {
        schema_version: 1,
        run_id: RUN.to_string(),
        question: "g".to_string(),
        started_at: "2026-01-01T00:00:00Z".to_string(),
        finished_at: None,
        outcome: None,
        iteration: 0,
        model: None,
        budget_usd: None,
        spend_usd: 0.0,
        billable: None,
        steps: vec![],
        artifact_path: None,
        error: None,
        paused_at: None,
    }
}
