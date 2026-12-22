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
fn stop_start_toggles_sentinel() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    assert!(!is_stopped(home, "dev"));
    cmd_fleet_stop(home, "dev").unwrap();
    assert!(is_stopped(home, "dev"));
    cmd_fleet_stop(home, "dev").unwrap(); // idempotent
    assert!(is_stopped(home, "dev"));
    cmd_fleet_start(home, "dev").unwrap();
    assert!(!is_stopped(home, "dev"));
    cmd_fleet_start(home, "dev").unwrap(); // idempotent on absent
    assert!(!is_stopped(home, "dev"));
}

fn write_pause(home: &Path, run_id: &str) {
    std::fs::write(
        paused_path(home, "dev"),
        format!("run_id: {run_id}\nrequested_at: t\n"),
    )
    .unwrap();
}

fn write_pause_now(home: &Path, run_id: &str) {
    std::fs::write(
        paused_path(home, "dev"),
        format!("run_id: {run_id}\nmode: {PAUSE_NOW_MODE}\nrequested_at: t\n"),
    )
    .unwrap();
}

#[test]
fn is_paused_matches_only_the_run_it_names() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    assert!(!is_paused(home, "dev", "r1"));
    assert!(!is_paused_any(home, "dev"));
    write_pause(home, "r1");
    assert!(is_paused(home, "dev", "r1"));
    // A stale sentinel for another run never pauses this one.
    assert!(!is_paused(home, "dev", "r2"));
    assert!(is_paused_any(home, "dev"));
    assert_eq!(paused_run_id(home, "dev").as_deref(), Some("r1"));
}

fn scope(run_id: &str) -> HaltScope<'_> {
    HaltScope {
        run_id,
        job_id: None,
        pausable: true,
        inner: None,
    }
}

#[test]
fn halt_signal_fires_on_either_sentinel_and_reports_stop_over_pause() {
    use crate::executor::dag::HaltReason;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    let (sig, _) = halt_signal(home, "dev", scope("r1"));
    assert_eq!(sig(), None);
    write_pause(home, "r1");
    assert_eq!(sig(), Some(HaltReason::Pause));
    // Both set: stop is reported, never pause.
    cmd_fleet_stop(home, "dev").unwrap();
    assert_eq!(sig(), Some(HaltReason::Stop));
    // Negative control: a pause for another run does not fire.
    cmd_fleet_start(home, "dev").unwrap();
    assert_eq!(halt_signal(home, "dev", scope("r2")).0(), None);
}

#[test]
fn a_now_request_upgrades_a_graceful_pause_already_seen() {
    use crate::executor::dag::HaltReason;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    let (sig, _) = halt_signal(home, "dev", scope("r1"));
    write_pause(home, "r1");
    assert_eq!(sig(), Some(HaltReason::Pause));
    // `pause --now` rewrites the sentinel; the next poll must see it.
    std::fs::write(
        paused_path(home, "dev"),
        format!("run_id: r1\nmode: {PAUSE_NOW_MODE}\n"),
    )
    .unwrap();
    assert_eq!(sig(), Some(HaltReason::PauseNow));
}

#[test]
fn a_graceful_rewrite_does_not_downgrade_a_decided_now_but_resume_still_clears() {
    use crate::executor::dag::HaltReason;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    let (sig, _) = halt_signal(home, "dev", scope("r1"));
    std::fs::write(
        paused_path(home, "dev"),
        format!("run_id: r1\nmode: {PAUSE_NOW_MODE}\n"),
    )
    .unwrap();
    assert_eq!(sig(), Some(HaltReason::PauseNow));
    write_pause(home, "r1");
    assert_eq!(
        sig(),
        Some(HaltReason::PauseNow),
        "a decided --now is locked"
    );
    // Resume (sentinel gone) still lifts it, and stop still outranks it.
    std::fs::remove_file(paused_path(home, "dev")).unwrap();
    assert_eq!(sig(), None);
    cmd_fleet_stop(home, "dev").unwrap();
    assert_eq!(sig(), Some(HaltReason::Stop));
}

#[test]
fn a_now_sentinel_for_another_run_never_pauses_this_one() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    std::fs::write(
        paused_path(home, "dev"),
        format!("run_id: r2\nmode: {PAUSE_NOW_MODE}\n"),
    )
    .unwrap();
    assert_eq!(halt_signal(home, "dev", scope("r1")).0(), None);
    assert_eq!(pause_reason(home, "dev", "r1"), None);
}

#[test]
fn a_cancel_during_a_graceful_pause_still_lands() {
    use crate::executor::dag::HaltReason;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    let (sig, latch) = halt_signal(home, "dev", cancel_scope("r1", "job-1", true));
    write_pause(home, "r1");
    assert_eq!(sig(), Some(HaltReason::Pause));
    // The graceful pause waits the turn out, so it decided nothing yet.
    request_cancel(home, "dev", "job-1").unwrap();
    assert_eq!(sig(), Some(HaltReason::Cancel));
    assert!(latch.is_set(), "the cancel decided this halt");
    // The latch keeps it stable across the executor's later polls.
    std::fs::remove_file(paused_path(home, "dev")).unwrap();
    assert_eq!(sig(), Some(HaltReason::Cancel));
}

/// A graceful pause decides nothing, so a limit that trips after it is seen
/// is the halt the executor stops on. A cancel landing after that must not
/// take the limit's halt over, exactly as when the limit came first.
#[test]
fn a_limit_after_a_graceful_pause_decides_and_a_later_cancel_waits() {
    use crate::executor::dag::HaltReason;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    let tripped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = tripped.clone();
    let limit: crate::executor::dag::HaltSignal = std::sync::Arc::new(move || {
        flag.load(std::sync::atomic::Ordering::SeqCst)
            .then(|| HaltReason::Limit("cap".into()))
    });
    let scope = HaltScope {
        inner: Some(limit),
        ..cancel_scope("r1", "job-1", true)
    };
    let (sig, latch) = halt_signal(home, "dev", scope);
    write_pause(home, "r1");
    assert_eq!(sig(), Some(HaltReason::Pause));
    tripped.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(sig(), Some(HaltReason::Limit("cap".into())));
    request_cancel(home, "dev", "job-1").unwrap();
    assert_eq!(sig(), Some(HaltReason::Limit("cap".into())));
    assert!(!latch.is_set(), "the limit decided this halt");
    assert!(is_cancel_for(home, "dev", "job-1"), "the request is kept");
}

#[test]
fn stop_unknown_fleet_errors() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(cmd_fleet_stop(tmp.path(), "nope").is_err());
}

#[test]
fn a_pause_sentinel_naming_a_path_is_not_a_run_id() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    let p = paused_path(home, "dev");
    for bad in ["../x", "a/b", ".."] {
        std::fs::write(&p, format!("run_id: {bad}\n")).unwrap();
        assert_eq!(paused_run_id(home, "dev"), None, "{bad}");
    }
    std::fs::write(&p, "run_id: fleet-dev-1\n").unwrap();
    assert_eq!(paused_run_id(home, "dev").as_deref(), Some("fleet-dev-1"));
}

fn cancel_scope<'a>(run_id: &'a str, job: &'a str, pausable: bool) -> HaltScope<'a> {
    HaltScope {
        run_id,
        job_id: Some(job),
        pausable,
        inner: None,
    }
}

#[test]
fn a_cancel_sentinel_round_trips_and_names_only_its_job() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    assert!(!is_cancel_for(home, "dev", "job-1"));
    request_cancel(home, "dev", "job-1").unwrap();
    assert!(is_cancel_for(home, "dev", "job-1"));
    assert!(!is_cancel_for(home, "dev", "job-2"));
    // Idempotent, and a second job's request does not replace the first.
    request_cancel(home, "dev", "job-1").unwrap();
    request_cancel(home, "dev", "job-2").unwrap();
    assert!(is_cancel_for(home, "dev", "job-1"));
    assert!(is_cancel_for(home, "dev", "job-2"));
    assert_eq!(
        sentinel_names(home),
        ["job-1", "job-2"],
        "no temp file left"
    );
}

fn sentinel_names(home: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(canceled_dir(home, "dev"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

#[test]
fn a_job_id_naming_a_path_is_never_a_request() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    for bad in ["../x", "a/b", "..", ""] {
        assert!(request_cancel(home, "dev", bad).is_err(), "{bad}");
        assert!(!is_cancel_for(home, "dev", bad), "{bad}");
        assert!(!clear_cancel(home, "dev", bad).unwrap(), "{bad}");
    }
}

#[test]
fn clear_cancel_removes_only_that_jobs_request() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    request_cancel(home, "dev", "job-2").unwrap();
    // A request for a later job survives the earlier job's cleanup.
    assert!(!clear_cancel(home, "dev", "job-1").unwrap());
    assert!(is_cancel_for(home, "dev", "job-2"));
    assert!(clear_cancel(home, "dev", "job-2").unwrap());
    assert!(!is_cancel_for(home, "dev", "job-2"));
    assert!(
        !clear_cancel(home, "dev", "job-2").unwrap(),
        "absent is Ok(false), not an error"
    );
}

/// The order review of #2821 found losing a request in the single-file
/// form: J1's request is stale, the loop claims J2, the operator asks to
/// cancel J2, then the claim-time sweep runs.
#[test]
fn the_claim_time_sweep_never_loses_a_request_for_the_claimed_job() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    request_cancel(home, "dev", "job-1").unwrap();
    request_cancel(home, "dev", "job-2").unwrap();
    let listed = cancel_requests(home, "dev").unwrap();
    assert_eq!(
        clear_listed_cancels(home, "dev", &listed, |id| id != "job-2").unwrap(),
        1
    );
    assert!(!is_cancel_for(home, "dev", "job-1"));
    assert!(is_cancel_for(home, "dev", "job-2"));
    // No directory yet is not an error.
    let fresh = tempfile::tempdir().unwrap();
    save_dev(fresh.path());
    assert!(cancel_requests(fresh.path(), "dev").unwrap().is_empty());
}

#[test]
fn the_sweep_skips_entries_that_are_not_requests() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    request_cancel(home, "dev", "job-1").unwrap();
    let dir = canceled_dir(home, "dev");
    std::fs::write(dir.join(".tmpAbC123"), "in flight").unwrap();
    std::fs::write(dir.join("not.a.segment"), "x").unwrap();
    std::fs::create_dir(dir.join("job-dir")).unwrap();
    let listed = cancel_requests(home, "dev").unwrap();
    assert_eq!(listed, ["job-1"], "only real requests are listed");
    assert_eq!(
        clear_listed_cancels(home, "dev", &listed, |_| true).unwrap(),
        1
    );
    assert_eq!(
        sentinel_names(home),
        [".tmpAbC123", "job-dir", "not.a.segment"]
    );
}

#[test]
fn concurrent_requests_for_distinct_jobs_all_land() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().to_path_buf();
    save_dev(&home);
    let ids: Vec<String> = (0..16).map(|i| format!("job-{i:02}")).collect();
    std::thread::scope(|s| {
        for id in &ids {
            let home = &home;
            s.spawn(move || request_cancel(home, "dev", id).unwrap());
        }
    });
    assert_eq!(sentinel_names(&home), ids, "every request, no temp file");
}

#[test]
fn a_cancel_outranks_pause_and_limit_and_is_outranked_only_by_stop() {
    use crate::executor::dag::HaltReason;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    let limit: crate::executor::dag::HaltSignal =
        std::sync::Arc::new(|| Some(HaltReason::Limit("cap".into())));
    let scope = HaltScope {
        inner: Some(limit),
        ..cancel_scope("r1", "job-1", true)
    };
    let (sig, latch) = halt_signal(home, "dev", scope);
    // All three pending at the deciding poll: Cancel outranks both.
    write_pause(home, "r1");
    request_cancel(home, "dev", "job-1").unwrap();
    assert_eq!(sig(), Some(HaltReason::Cancel));
    assert!(latch.is_set());
    // Stop outranks cancel, even after it decided.
    cmd_fleet_stop(home, "dev").unwrap();
    assert_eq!(sig(), Some(HaltReason::Stop));
}

/// The reviewer's race: a limit (or a pause) halted the run first, then a
/// cancel landed before the loop read the latch. The halt keeps its own
/// reason and the latch stays clear, so the cap's handling is not skipped.
#[test]
fn a_cancel_after_a_limit_or_pause_decided_does_not_take_the_halt_over() {
    use crate::executor::dag::HaltReason;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    let limit: crate::executor::dag::HaltSignal =
        std::sync::Arc::new(|| Some(HaltReason::Limit("cap".into())));
    let scope = HaltScope {
        inner: Some(limit),
        ..cancel_scope("r1", "job-1", true)
    };
    let (sig, latch) = halt_signal(home, "dev", scope);
    assert_eq!(sig(), Some(HaltReason::Limit("cap".into())));
    request_cancel(home, "dev", "job-1").unwrap();
    assert_eq!(sig(), Some(HaltReason::Limit("cap".into())));
    assert!(!latch.is_set(), "the cap decided this halt");
    assert!(is_cancel_for(home, "dev", "job-1"), "the request is kept");

    // A pause decided first: the cancel waits for the resumed iteration.
    let (sig, latch) = halt_signal(home, "dev", cancel_scope("r2", "job-2", true));
    write_pause_now(home, "r2");
    assert_eq!(sig(), Some(HaltReason::PauseNow));
    request_cancel(home, "dev", "job-2").unwrap();
    assert_eq!(sig(), Some(HaltReason::PauseNow));
    assert!(!latch.is_set(), "the pause decided this halt");
    // A stop still outranks the decided pause.
    cmd_fleet_stop(home, "dev").unwrap();
    assert_eq!(sig(), Some(HaltReason::Stop));
    assert!(!latch.is_set());
    cmd_fleet_start(home, "dev").unwrap();

    // A decided pause that is then lifted: the executor already halted on
    // the pause, so a later cancel still does not take the halt over
    // (PR #2823 second review). The request waits for the next iteration.
    let (sig, latch) = halt_signal(home, "dev", cancel_scope("r3", "job-3", true));
    write_pause_now(home, "r3");
    assert_eq!(sig(), Some(HaltReason::PauseNow));
    std::fs::remove_file(paused_path(home, "dev")).unwrap();
    request_cancel(home, "dev", "job-3").unwrap();
    assert_eq!(sig(), None, "the decided pause no longer holds");
    assert!(!latch.is_set(), "the pause decided this halt");
    assert!(is_cancel_for(home, "dev", "job-3"), "the request is kept");
}

#[test]
fn the_latch_keeps_reporting_cancel_after_the_sentinel_is_gone() {
    use crate::executor::dag::HaltReason;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    let (sig, latch) = halt_signal(home, "dev", cancel_scope("r1", "job-1", true));
    assert_eq!(sig(), None);
    request_cancel(home, "dev", "job-1").unwrap();
    assert_eq!(sig(), Some(HaltReason::Cancel));
    std::fs::remove_file(canceled_path(home, "dev", "job-1")).unwrap();
    assert_eq!(sig(), Some(HaltReason::Cancel), "one outcome, one answer");
    assert!(latch.is_set());
}

#[test]
fn cancel_fires_even_when_the_run_is_not_pausable() {
    use crate::executor::dag::HaltReason;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    let (sig, _) = halt_signal(home, "dev", cancel_scope("r1", "job-1", false));
    // Pause is skipped when not pausable...
    write_pause(home, "r1");
    assert_eq!(sig(), None);
    // ...but a cancel still fires.
    request_cancel(home, "dev", "job-1").unwrap();
    assert_eq!(sig(), Some(HaltReason::Cancel));
}

#[test]
fn a_stale_cancel_for_another_job_never_fires_and_none_scope_never_cancels() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    request_cancel(home, "dev", "job-old").unwrap();
    let (sig, latch) = halt_signal(home, "dev", cancel_scope("r1", "job-new", true));
    assert_eq!(sig(), None);
    assert!(!latch.is_set());
    let (sig, _) = halt_signal(home, "dev", scope("r1"));
    assert_eq!(sig(), None, "job_id: None can never cancel");
}

/// The planning poll trips on the claimed job's cancel and on the
/// kill-switch, never on a pause or another job's cancel; the latch is
/// set only when the cancel, not the stop, is what it saw.
#[test]
fn the_planning_signal_trips_on_its_jobs_cancel_and_on_stop() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    save_dev(home);
    request_cancel(home, "dev", "job-old").unwrap();
    write_pause(home, "r1");
    let (sig, latch) = planning_signal(home, "dev", Some("job-1"));
    assert!(
        !sig(),
        "a pause or another job's cancel does not halt planning"
    );
    request_cancel(home, "dev", "job-1").unwrap();
    assert!(sig());
    assert!(latch.is_set());

    let (sig, latch) = planning_signal(home, "dev", Some("job-2"));
    cmd_fleet_stop(home, "dev").unwrap();
    assert!(sig());
    assert!(!latch.is_set(), "a stop is not a cancel");
    let (sig, latch) = planning_signal(home, "dev", None);
    assert!(sig(), "no job: the kill-switch alone");
    assert!(!latch.is_set());
}
