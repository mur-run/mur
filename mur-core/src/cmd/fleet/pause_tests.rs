use super::*;
use mur_common::fleet::Fleet;

fn save_dev(home: &Path) {
    store::save_fleet(
        home,
        &Fleet {
            name: "dev".into(),
            display_name: String::new(),
            goal: "g".into(),
            router: None,
            members: vec!["pm".into()],
            channel_id: "fleet-dev".into(),
            procedure: vec![],
            team_id: None,
            rules: vec![],
            skills: vec![],
            loop_cfg: None,
            parallel: None,
            hitl: None,
            requires_programs: vec![],
            limits: None,
            needs: vec![],
        },
    )
    .unwrap();
}

#[test]
fn pause_with_no_running_run_is_refused_and_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    save_dev(home.path());
    let err =
        cmd_fleet_pause(home.path(), "dev", PauseMode::Graceful).expect_err("nothing to pause");
    assert_eq!(format!("{err}"), "fleet 'dev' has no running run to pause");
    assert!(!control::paused_path(home.path(), "dev").exists());
}

#[test]
fn pause_on_a_stopped_fleet_is_refused() {
    let home = tempfile::tempdir().unwrap();
    save_dev(home.path());
    control::cmd_fleet_stop(home.path(), "dev").unwrap();
    let err = cmd_fleet_pause(home.path(), "dev", PauseMode::Graceful).expect_err("stopped");
    assert_eq!(
        format!("{err}"),
        "fleet 'dev' is stopped; stop wins over pause"
    );
    assert!(!control::paused_path(home.path(), "dev").exists());
}

fn checkpoint_for(run_id: &str) -> checkpoint::Checkpoint {
    checkpoint::Checkpoint {
        schema: checkpoint::CHECKPOINT_SCHEMA,
        run_id: run_id.into(),
        iteration_run_id: format!("{run_id}-0"),
        fleet: "dev".into(),
        iteration: 0,
        spent_usd: 0.0,
        active_elapsed_ms: 0,
        stuck_elapsed_ms: 0,
        start_seq: 0,
        job_id: None,
        goal_override: None,
        deadline_ms: 60_000,
        stuck_ms: None,
        cost_usd: None,
        hitl_unanswered: "defer".into(),
        target_cwd: None,
        procedure: vec![],
        paused_at: "t".into(),
        binary_version: "test".into(),
    }
}

/// Design §8.5 / §10 "Stale sentinel": the lock is held on the first
/// look, then the loop checkpoints and releases it before the second.
/// That run paused; `pause` must say so, not "finished".
#[test]
fn a_run_that_checkpoints_while_pause_looks_is_reported_paused() {
    let home = tempfile::tempdir().unwrap();
    save_dev(home.path());
    let mut calls = 0;
    let mut is_held = || {
        calls += 1;
        if calls == 1 {
            return true;
        }
        checkpoint::save(home.path(), &checkpoint_for("r1")).unwrap();
        false
    };
    assert_eq!(poll(home.path(), "dev", "r1", &mut is_held), Poll::Paused);
}

/// Negative control: the lock goes away with no checkpoint — finished.
#[test]
fn a_run_that_exits_without_a_checkpoint_is_reported_finished() {
    let home = tempfile::tempdir().unwrap();
    save_dev(home.path());
    let mut calls = 0;
    let mut is_held = || {
        calls += 1;
        calls == 1
    };
    assert_eq!(poll(home.path(), "dev", "r1", &mut is_held), Poll::Finished);
}

#[test]
fn phase_is_paused_only_once_the_record_says_so() {
    use crate::run_status::{RUN_SCHEMA, RunKind, RunState, State};
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    save_dev(h);
    assert_eq!(phase(h, "dev"), PausePhase::None, "no sentinel");
    std::fs::write(control::paused_path(h, "dev"), "run_id: r1\n").unwrap();
    // Sentinel, no live run, no Paused record: nothing is pausing.
    assert_eq!(phase(h, "dev"), PausePhase::None);
    let now = chrono::Utc::now();
    let rec = RunState {
        schema: RUN_SCHEMA,
        run_id: "r1".into(),
        // A fleet run is recorded in its fleet's tree (#2316).
        channel_id: Some("fleet-dev".into()),
        kind: RunKind::Fleet,
        label: "fleet dev loop".into(),
        pid: 1,
        started_at: now,
        last_heartbeat_at: Some(now),
        state: State::Paused,
        steps: vec![],
        blocked_on: None,
        binary_version: "test".into(),
        build_sha: String::new(),
    };
    crate::run_status::store::save(h, &rec).unwrap();
    assert_eq!(phase(h, "dev"), PausePhase::Paused);
    // A sentinel for another run never reads as this fleet being paused
    // by r1's record.
    std::fs::write(control::paused_path(h, "dev"), "run_id: r2\n").unwrap();
    assert_eq!(phase(h, "dev"), PausePhase::None);
}

/// #2554: a crashed loop leaves progress with no `finished_at`. A one-shot
/// run then holds the lock, but it writes no progress and reads no pause
/// marker, so that stale record must not make it the run to pause.
#[test]
fn a_one_shot_run_over_a_crashed_loops_progress_is_not_pausable() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    save_dev(h);
    unfinished_progress("r1").save(h, "dev");
    let lock = run_lock::acquire_one_shot(h, "dev").unwrap();
    assert!(!pausable(h, "dev"));
    let err =
        cmd_fleet_pause(h, "dev", PauseMode::Graceful).expect_err("a one-shot cannot be paused");
    assert_eq!(
        format!("{err}"),
        "fleet 'dev' is on a one-shot run, which cannot be paused; only a `--loop` run can"
    );
    assert!(
        !control::paused_path(h, "dev").exists(),
        "no pause marker for a run that will never read it"
    );
    drop(lock);
}

/// #2554 review: the same, with pause landing after the one-shot took the
/// run lock but before it rewrote the crashed loop's owner file.
#[test]
fn a_one_shot_is_not_pausable_before_its_owner_file_is_written() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    save_dev(h);
    drop(run_lock::acquire(h, "dev").unwrap());
    unfinished_progress("r1").save(h, "dev");
    let lock = run_lock::acquire_one_shot_before_owner_write(h, "dev");
    assert!(!pausable(h, "dev"));
    cmd_fleet_pause(h, "dev", PauseMode::Graceful).expect_err("a one-shot cannot be paused");
    assert!(!control::paused_path(h, "dev").exists());
    drop(lock);
}

fn unfinished_progress(run_id: &str) -> crate::cmd::fleet::progress::RunProgress {
    crate::cmd::fleet::progress::RunProgress {
        schema_version: 1,
        run_id: run_id.into(),
        question: "g".into(),
        started_at: "t".into(),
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

/// A goal-mode loop holds the run lock and writes progress but queues no
/// job: it must still read as pausable, or the Hub never offers Pause.
#[test]
fn a_goal_loop_with_no_jobs_is_pausable_while_it_holds_the_lock() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    save_dev(h);
    assert!(!pausable(h, "dev"), "no run");
    unfinished_progress("r1").save(h, "dev");
    assert!(
        super::super::jobs::list_jobs(h, "dev")
            .unwrap_or_default()
            .is_empty()
    );
    assert!(!pausable(h, "dev"), "progress alone is not a live run");
    let lock = run_lock::acquire(h, "dev").unwrap();
    assert!(pausable(h, "dev"));
    control::cmd_fleet_stop(h, "dev").unwrap();
    assert!(!pausable(h, "dev"), "stop wins over pause");
    drop(lock);
}

#[test]
fn pause_unknown_fleet_errors() {
    let home = tempfile::tempdir().unwrap();
    assert!(cmd_fleet_pause(home.path(), "nope", PauseMode::Graceful).is_err());
}

#[path = "pause_sentinel_tests.rs"]
mod sentinel;

// ── #2492: `pause` is graceful by default, `--now` cancels ───────────────

#[test]
fn a_graceful_pause_writes_no_mode_line_and_now_writes_one() {
    let home = tempfile::TempDir::new().unwrap();
    let h = home.path();
    save_dev(h);
    let graceful = write_pause_sentinel(h, "dev", "r1", PauseMode::Graceful).unwrap();
    assert!(!graceful.now);
    assert!(!control::pause_request(h, "dev").unwrap().now);

    let now = write_pause_sentinel(h, "dev", "r1", PauseMode::Now).unwrap();
    assert!(now.now);
    let read = control::pause_request(h, "dev").unwrap();
    assert!(read.now, "the sentinel must carry the --now request");
    assert_eq!(read.run_id, "r1");
}

#[test]
fn a_later_graceful_pause_cannot_downgrade_a_now_already_seen() {
    use crate::executor::dag::HaltReason;
    let home = tempfile::TempDir::new().unwrap();
    let h = home.path();
    save_dev(h);
    let (sig, _) = control::halt_signal(
        h,
        "dev",
        control::HaltScope {
            run_id: "r1",
            job_id: None,
            pausable: true,
            inner: None,
        },
    );
    write_pause_sentinel(h, "dev", "r1", PauseMode::Now).unwrap();
    assert_eq!(sig(), Some(HaltReason::PauseNow));
    let later = write_pause_sentinel(h, "dev", "r1", PauseMode::Graceful).unwrap();
    assert!(
        later.now,
        "the later request reports the --now that took effect"
    );
    assert!(control::pause_request(h, "dev").unwrap().now);
    assert_eq!(sig(), Some(HaltReason::PauseNow));
}

#[test]
fn a_graceful_pause_before_the_first_poll_cannot_downgrade_a_pending_now() {
    // #2948 review: both writes land before the executor ever polls, so the
    // signal's own latch cannot save `--now`; the sentinel writer must.
    use crate::executor::dag::HaltReason;
    let home = tempfile::TempDir::new().unwrap();
    let h = home.path();
    save_dev(h);
    write_pause_sentinel(h, "dev", "r1", PauseMode::Now).unwrap();
    let later = write_pause_sentinel(h, "dev", "r1", PauseMode::Graceful).unwrap();
    assert!(later.now);
    let held = control::pause_request(h, "dev").unwrap();
    assert!(held.now, "the sentinel still asks --now");
    assert_eq!(
        held.request_id, later.request_id,
        "the later request owns cleanup"
    );
    let (sig, _) = control::halt_signal(
        h,
        "dev",
        control::HaltScope {
            run_id: "r1",
            job_id: None,
            pausable: true,
            inner: None,
        },
    );
    assert_eq!(sig(), Some(HaltReason::PauseNow));
}

#[test]
fn a_pending_now_for_another_run_does_not_upgrade_a_graceful_pause() {
    let home = tempfile::TempDir::new().unwrap();
    let h = home.path();
    save_dev(h);
    write_pause_sentinel(h, "dev", "stale", PauseMode::Now).unwrap();
    let mine = write_pause_sentinel(h, "dev", "r1", PauseMode::Graceful).unwrap();
    assert!(!mine.now);
    assert!(!control::pause_request(h, "dev").unwrap().now);
}

#[test]
fn a_now_after_resume_starts_fresh() {
    // Removing the sentinel (resume, stop, cleanup) ends the pending --now.
    let home = tempfile::TempDir::new().unwrap();
    let h = home.path();
    save_dev(h);
    let first = write_pause_sentinel(h, "dev", "r1", PauseMode::Now).unwrap();
    assert!(control::remove_pause_if_unchanged(h, "dev", &first));
    let next = write_pause_sentinel(h, "dev", "r1", PauseMode::Graceful).unwrap();
    assert!(!next.now);
}

#[test]
fn graceful_waits_out_a_long_turn_and_now_stays_short() {
    // One member turn took 877 s; the old 120 s bound would time out on it.
    assert!(PauseMode::Graceful.wait() > Duration::from_secs(877));
    assert!(PauseMode::Now.wait() <= Duration::from_secs(120));
    assert_eq!(PauseMode::default(), PauseMode::Graceful);
}
