//! Running-job cancel races the PR #2823 review asked to pin down: a cancel
//! that lands beside the cost cap, a cancel naming another job that appears
//! mid-run, the `job_canceled` spend figure on a later iteration, and the
//! order of "save the outcome" and "drop the request" when the save fails.
//! The second review added the loop-level orderings: cap first then cancel,
//! a lifted pause then cancel, and a failed save with a second job queued.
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
    assert!(
        !super::cancel::record_cancel(&c, &latch, Some(&mut claimed.clone()), &progress),
        "the caller is told the outcome did not reach disk"
    );
    assert!(
        control::is_cancel_for(home, "dev", &claimed.id),
        "the outcome is not on disk, so the request is kept"
    );
    assert!(
        job_notes(home).is_empty(),
        "no job_canceled for an unsaved outcome"
    );

    std::fs::remove_file(&dir).unwrap();
    std::fs::rename(&aside, &dir).unwrap();
    assert_eq!(
        job(home, &claimed.id).status,
        mur_common::fleet::JobStatus::Running,
        "what a restart sees: still running, request still there"
    );
    assert!(super::cancel::record_cancel(
        &c,
        &latch,
        Some(&mut claimed),
        &progress
    ));
    assert_eq!(
        job(home, &claimed.id).status,
        mur_common::fleet::JobStatus::Canceled
    );
    assert!(!control::canceled_path(home, "dev", &claimed.id).exists());
}

/// The job the loop is running right now (the fake member's hooks have no
/// other way to learn its id).
fn running_job(home: &Path) -> String {
    jobs::list_jobs_raw(home, "dev")
        .unwrap()
        .into_iter()
        .find(|j| j.status == mur_common::fleet::JobStatus::Running)
        .expect("a running job")
        .id
}

fn cancel_running(home: &Path) {
    control::request_cancel(home, "dev", &running_job(home)).unwrap();
}

#[cfg(unix)]
fn set_jobs_writable(home: &Path, writable: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if writable { 0o755 } else { 0o555 };
    std::fs::set_permissions(
        jobs::jobs_dir(home, "dev"),
        std::fs::Permissions::from_mode(mode),
    )
    .unwrap();
}

/// The original review order at loop level: the cost cap decides the halt
/// first (turn 0's usage spends it while turn 1 is in flight), and the cancel
/// lands only after, while the executor is cancelling turn 1. The cap keeps
/// its handling: `Budget`, the cap's wording, no `job_canceled` note.
#[tokio::test]
async fn a_cancel_landing_after_the_cap_decided_does_not_relabel_the_halt() {
    if !sockets_enabled() {
        return;
    }
    let _env = quiet_env();
    let (_tmp, home, _turns) = fixture_with(
        |_, _| {},
        |_| true,
        Member {
            turn0_tokens: 10_000,
            two_steps: true,
            parallel: true,
            hold_turn: Some(1),
            on_cancel: Some(cancel_running),
            ..Member::default()
        },
    );
    let first = jobs::enqueue_job(&home, "dev", "first", "cli").unwrap();
    let second = jobs::enqueue_job(&home, "dev", "second", "cli").unwrap();

    let (stop, iterations, _) = run_guarded(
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
    assert_eq!(
        stop,
        LoopStop::Budget,
        "the cap decided, so the cap ends the run"
    );
    assert_eq!(iterations, 1);
    let c = job(&home, &first.id);
    assert_eq!(c.status, mur_common::fleet::JobStatus::Canceled);
    assert_ne!(
        c.error.as_deref(),
        Some(super::cancel::CANCEL_JOB_ERROR),
        "the job keeps the cap's reason"
    );
    assert!(
        job_notes(&home).is_empty(),
        "no job_canceled for a cap halt"
    );
    assert_eq!(
        job(&home, &second.id).status,
        mur_common::fleet::JobStatus::Queued
    );
}

/// PR #2823 second review, P1-a: a pause decides the halt, the pause is
/// lifted, and a cancel lands before the loop settles. The executor halted
/// on the pause, so the late cancel must not take the halt over: no cancel
/// wording, no `job_canceled` note, and the request is left for a later
/// claim instead of being consumed as if it had been honoured.
#[tokio::test]
async fn a_cancel_after_a_lifted_pause_decided_does_not_relabel_the_halt() {
    if !sockets_enabled() {
        return;
    }
    let _env = quiet_env();
    let (_tmp, home, _turns) = fixture_with(
        |n, home| {
            if n == 0 {
                std::fs::write(
                    control::paused_path(home, "dev"),
                    // `--now`: a plain pause waits for the turn, and this
                    // turn is held open until a cancel reaches it.
                    format!(
                        "run_id: {RUN}\nmode: {}\nrequested_at: t\n",
                        control::PAUSE_NOW_MODE
                    ),
                )
                .unwrap();
            }
        },
        |_| true,
        Member {
            hold_turn: Some(0),
            on_cancel: Some(|home| {
                std::fs::remove_file(control::paused_path(home, "dev")).unwrap();
                cancel_running(home);
            }),
            ..Member::default()
        },
    );
    let only = jobs::enqueue_job(&home, "dev", "only", "cli").unwrap();

    let (stop, iterations, _) = run(&home, 3).await;
    assert_eq!(iterations, 1);
    // The lifted pause takes the generic halted path (the run ends); what
    // matters here is that it is not read as the operator's cancel.
    assert_eq!(stop, LoopStop::Stopped);
    assert_ne!(
        job(&home, &only.id).error.as_deref(),
        Some(super::cancel::CANCEL_JOB_ERROR)
    );
    assert!(
        job_notes(&home).is_empty(),
        "the cancel did not decide this halt"
    );
    assert!(
        control::is_cancel_for(&home, "dev", &only.id),
        "an unhonoured request is not consumed"
    );
}

/// A graceful pause is seen by a poll first, and the operator cancels the job
/// while that same turn is still in flight. A graceful pause does not
/// interrupt the turn, so it must not decide the halt: the later cancel still
/// reaches the member and the job ends `Canceled`, with no checkpoint for it.
/// (Before the fix the pause was latched on first sight and the turn ran to
/// completion, holding the cancel for the whole wait.)
#[tokio::test]
async fn a_cancel_after_a_graceful_pause_was_seen_still_cancels_the_job() {
    if !sockets_enabled() {
        return;
    }
    let _env = quiet_env();
    let ordered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ordered_for_member = ordered.clone();
    let (_tmp, home, _turns) = fixture_with(
        move |n, home| {
            if n == 0 {
                // No `mode:` line: a graceful pause, written once the turn is
                // in flight. The cancel is ordered on an observed poll, not a
                // sleep. The baseline is read only AFTER the pause landed, so
                // every counted poll started after it; two of them (one may
                // have been mid-read during the write) means at least one saw
                // the pause on its own, before any cancel existed.
                let home = home.to_path_buf();
                std::fs::write(
                    control::paused_path(&home, "dev"),
                    format!("run_id: {RUN}\nrequested_at: t\n"),
                )
                .unwrap();
                let before = control::poll_count::get(&home);
                let ordered = ordered_for_member.clone();
                std::thread::spawn(move || {
                    let give_up = std::time::Instant::now() + std::time::Duration::from_secs(15);
                    while control::poll_count::get(&home) < before + 2 {
                        if std::time::Instant::now() >= give_up {
                            // Leave the job uncancelled: the test then fails on
                            // `ordered` instead of passing down another path.
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    ordered.store(true, std::sync::atomic::Ordering::SeqCst);
                    cancel_running(&home);
                });
            }
        },
        |_| true,
        Member {
            hold_turn: Some(0),
            ..Member::default()
        },
    );
    let only = jobs::enqueue_job(&home, "dev", "only", "cli").unwrap();

    let (stop, iterations, _) = run(&home, 3).await;
    assert!(
        ordered.load(std::sync::atomic::Ordering::SeqCst),
        "the cancel must follow two polls that saw the graceful pause"
    );
    assert_eq!(iterations, 1);
    // The pause sentinel is still there, so the run pauses between iterations.
    assert_eq!(stop, LoopStop::Paused);
    let c = job(&home, &only.id);
    assert_eq!(c.status, mur_common::fleet::JobStatus::Canceled);
    assert_eq!(c.error.as_deref(), Some(super::cancel::CANCEL_JOB_ERROR));
    assert!(!control::canceled_path(&home, "dev", &only.id).exists());
    assert_eq!(job_notes(&home).len(), 1, "one job_canceled note");
    let cp = checkpoint::load(&home, "dev", RUN)
        .unwrap()
        .expect("between-iterations pause");
    assert_eq!(cp.job_id, None, "no checkpoint for the cancelled job");
}

/// PR #2823 second review, P1-b, end to end: the cancelled job's outcome
/// cannot be saved and a second job is queued. The loop must not claim the
/// second job (that claim's sweep would drop the first job's request while
/// it still reads `Running`). The run ends; once the store is writable again
/// the next run records the cancel first, then runs the second job.
#[cfg(unix)]
#[tokio::test]
async fn a_cancel_whose_outcome_cannot_be_saved_survives_to_the_next_claim() {
    if !sockets_enabled() {
        return;
    }
    let _env = quiet_env();
    let (_tmp, home, _turns) = fixture_with(
        |n, home| {
            if n == 0 {
                cancel_running(home);
            }
        },
        |n| n >= 1,
        Member {
            hold_turn: Some(0),
            on_cancel: Some(|home| set_jobs_writable(home, false)),
            ..Member::default()
        },
    );
    let first = jobs::enqueue_job(&home, "dev", "first", "cli").unwrap();
    let second = jobs::enqueue_job(&home, "dev", "second", "cli").unwrap();

    let ended = run_guarded(
        &home,
        "dev",
        Some(4),
        None,
        None,
        Some(RUN.into()),
        None,
        None,
    )
    .await;
    set_jobs_writable(&home, true);
    let (stop, iterations, _) = ended.expect("the loop ends cleanly, it does not error");
    assert_eq!(stop, LoopStop::IterationFailed);
    assert_eq!(iterations, 1);
    assert_eq!(
        job(&home, &first.id).status,
        mur_common::fleet::JobStatus::Running,
        "the outcome never reached disk"
    );
    assert!(
        control::is_cancel_for(&home, "dev", &first.id),
        "the request survives: no second claim swept it"
    );
    assert_eq!(
        job(&home, &second.id).status,
        mur_common::fleet::JobStatus::Queued
    );
    assert!(
        job_notes(&home).is_empty(),
        "no job_canceled for an unsaved outcome"
    );

    // The next run's claim records the cancel before it sweeps.
    let (stop, _, _) = run_guarded(
        &home,
        "dev",
        Some(4),
        None,
        None,
        Some(format!("{RUN}-again")),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(stop, LoopStop::Converged);
    let c = job(&home, &first.id);
    assert_eq!(c.status, mur_common::fleet::JobStatus::Canceled);
    assert_eq!(c.error.as_deref(), Some(super::cancel::CANCEL_JOB_ERROR));
    assert!(!control::canceled_path(&home, "dev", &first.id).exists());
    assert_eq!(
        job(&home, &second.id).status,
        mur_common::fleet::JobStatus::Done
    );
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
