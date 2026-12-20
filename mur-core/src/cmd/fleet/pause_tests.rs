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

/// Names of leftover temp files in the fleet dir. A directory read error
/// fails the test instead of silently shrinking the list.
fn leftover_tmp(home: &Path) -> Vec<String> {
    let dir = store::fleet_dir(home, "dev");
    std::fs::read_dir(&dir)
        .unwrap()
        .collect::<std::io::Result<Vec<_>>>()
        .unwrap()
        .into_iter()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".tmp") || n.ends_with(".tmp"))
        .collect()
}

fn denied(tmp: tempfile::NamedTempFile) -> tempfile::PersistError {
    tempfile::PersistError {
        error: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        file: tmp,
    }
}

fn target_in(home: &Path) -> PathBuf {
    let target = control::paused_path(home, "dev");
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    target
}

/// How long a [`Rendezvous`] waits for the other writer before failing the
/// test, so a stuck peer surfaces as a failure rather than a CI timeout.
const RENDEZVOUS_DEADLINE: Duration = Duration::from_secs(30);

/// A reusable meeting point for `parties` threads that, unlike
/// [`std::sync::Barrier`], cannot hang: a party that panics breaks it (via
/// [`RendezvousSeat`]), which releases everyone waiting, and every wait is
/// bounded by [`RENDEZVOUS_DEADLINE`] (#2829 review).
struct Rendezvous {
    parties: usize,
    /// (arrivals so far across all rounds, broken by a panicking party)
    state: std::sync::Mutex<(usize, bool)>,
    cv: std::sync::Condvar,
}

impl Rendezvous {
    fn new(parties: usize) -> Self {
        Self {
            parties,
            state: std::sync::Mutex::new((0, false)),
            cv: std::sync::Condvar::new(),
        }
    }

    /// Wait until every party has reached `round` (1-based). Returns `false`
    /// when another party failed first: the caller should stop quietly and
    /// let that party's panic be the reported failure. Panics on timeout.
    fn wait(&self, round: usize) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.0 += 1;
        self.cv.notify_all();
        let goal = self.parties * round;
        let (st, timeout) = self
            .cv
            .wait_timeout_while(st, RENDEZVOUS_DEADLINE, |st| !st.1 && st.0 < goal)
            .unwrap_or_else(|e| e.into_inner());
        if st.1 {
            return false;
        }
        assert!(
            !timeout.timed_out(),
            "rendezvous round {round}: only {} of {goal} arrivals within {RENDEZVOUS_DEADLINE:?}",
            st.0
        );
        true
    }

    fn seat(&self) -> RendezvousSeat<'_> {
        RendezvousSeat(self)
    }
}

/// Held by each party for its whole run: if the party panics, dropping the
/// seat breaks the rendezvous so the others stop waiting for it.
struct RendezvousSeat<'a>(&'a Rendezvous);

impl Drop for RendezvousSeat<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let mut st = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            st.1 = true;
            self.0.cv.notify_all();
        }
    }
}

/// #2828 deterministic overlap: both writers hold a staged temp file at the
/// same moment, so the old shared `<sentinel>.tmp` could not have served
/// both. Neither wait sits inside the persist seam, so a denied replace that
/// re-entered it could not hang. The waits go through [`Rendezvous`], so a
/// writer that fails while staging or checking fails the test instead of
/// leaving its peer parked forever.
#[test]
fn two_writers_hold_distinct_temp_files_at_the_same_time() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    save_dev(h);
    let meet = Rendezvous::new(2);
    let seen_together = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for id in ["run-a", "run-b"] {
            let (meet, seen) = (&meet, &seen_together);
            s.spawn(move || {
                let _seat = meet.seat();
                let (tmp, _) =
                    stage_pause_sentinel(h, "dev", id, PauseMode::Graceful).expect("stage");
                if !meet.wait(1) {
                    return;
                }
                seen.fetch_max(leftover_tmp(h).len(), std::sync::atomic::Ordering::SeqCst);
                if !meet.wait(2) {
                    return;
                }
                commit_pause_sentinel(h, "dev", tmp, &mut |t, p| t.persist(p).map(|_| ()))
                    .expect("write must not fail");
            });
        }
    });
    assert_eq!(
        seen_together.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "both temp files must coexist before either persists"
    );
    let got = control::paused_run_id(h, "dev").expect("sentinel parses");
    assert!(got == "run-a" || got == "run-b", "torn run_id: {got:?}");
    assert!(leftover_tmp(h).is_empty());
}

/// A party that fails before the first round must release its peer instead
/// of leaving it waiting: this is the hang the plain `Barrier` had.
#[test]
fn a_failing_party_releases_its_peer_from_the_rendezvous() {
    let meet = Rendezvous::new(2);
    let started = Instant::now();
    let (peer, failer) = std::thread::scope(|s| {
        let peer = s.spawn(|| {
            let _seat = meet.seat();
            meet.wait(1)
        });
        let failer = s.spawn(|| {
            let _seat = meet.seat();
            panic!("staging failed");
        });
        (peer.join(), failer.join())
    });
    assert!(failer.is_err(), "the failing party panicked");
    assert_eq!(peer.ok(), Some(false), "the peer was released, not passed");
    assert!(
        started.elapsed() < RENDEZVOUS_DEADLINE,
        "released, not timed out"
    );
}

/// Assert `text` is one whole sentinel body for one of `ids`: exactly the
/// three lines, a known run, a request id that parses as a UUID, a timestamp
/// that parses in full, and the final newline.
fn assert_whole_body(text: &str, ids: &[String]) {
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "torn body: {text:?}");
    let run = lines[0].strip_prefix("run_id: ").unwrap_or_default();
    assert!(ids.iter().any(|i| i == run), "torn run_id line: {text:?}");
    let req = lines[1].strip_prefix("request_id: ").unwrap_or_default();
    assert!(
        uuid::Uuid::parse_str(req).is_ok(),
        "torn request_id: {text:?}"
    );
    let at = lines[2].strip_prefix("requested_at: ").unwrap_or_default();
    assert!(
        chrono::DateTime::parse_from_rfc3339(at).is_ok(),
        "torn timestamp: {text:?}"
    );
    assert!(text.ends_with('\n'), "unterminated body: {text:?}");
}

/// How long the reader test may run before it gives up waiting for its first
/// successful read during the writes.
const READER_DEADLINE: Duration = Duration::from_secs(30);

/// A reader running throughout the writes must only ever see a complete
/// body, never a half-written or empty sentinel. The writers keep going until
/// the reader has made at least one successful read while they were writing,
/// so the test cannot pass by never reading anything.
#[test]
fn a_concurrent_reader_never_sees_a_torn_sentinel() {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
    let home = tempfile::tempdir().unwrap();
    save_dev(home.path());
    let ids: Vec<String> = (0..8).map(|i| format!("run-{i}")).collect();
    let barrier = std::sync::Barrier::new(ids.len() + 1);
    let done = AtomicBool::new(false);
    let reads = AtomicU32::new(0);
    let target = control::paused_path(home.path(), "dev");
    let deadline = Instant::now() + READER_DEADLINE;
    std::thread::scope(|s| {
        let reader = s.spawn(|| {
            barrier.wait();
            while !done.load(SeqCst) {
                match std::fs::read_to_string(&target) {
                    Ok(text) => {
                        assert_whole_body(&text, &ids);
                        reads.fetch_add(1, SeqCst);
                    }
                    // Before the first write; on Windows also mid-replace.
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                        ) => {}
                    Err(e) => panic!("unexpected read error: {e}"),
                }
            }
        });
        let writers: Vec<_> = ids
            .iter()
            .map(|id| {
                let (h, barrier, reads) = (home.path(), &barrier, &reads);
                s.spawn(move || {
                    barrier.wait();
                    let mut n = 0;
                    while n < 10 || reads.load(SeqCst) == 0 {
                        assert!(Instant::now() < deadline, "reader never read the sentinel");
                        write_pause_sentinel(h, "dev", id, PauseMode::Graceful)
                            .expect("write must not fail");
                        n += 1;
                    }
                })
            })
            .collect();
        // Collect every writer's outcome before acting on any: a panicking
        // writer must still let the reader stop, or the scope would wait on
        // it forever and CI would show a timeout instead of the failure.
        let outcomes: Vec<_> = writers.into_iter().map(|w| w.join()).collect();
        done.store(true, SeqCst);
        let read = reader.join();
        for o in outcomes {
            if let Err(p) = o {
                std::panic::resume_unwind(p);
            }
        }
        if let Err(p) = read {
            std::panic::resume_unwind(p);
        }
    });
    assert!(
        reads.load(SeqCst) > 0,
        "the reader must have read during the writes"
    );
    assert_whole_body(&std::fs::read_to_string(&target).unwrap(), &ids);
    assert!(leftover_tmp(home.path()).is_empty());
}

#[test]
fn a_failed_persist_leaves_the_old_sentinel_and_no_temp_file() {
    let home = tempfile::tempdir().unwrap();
    save_dev(home.path());
    let target = target_in(home.path());
    std::fs::write(&target, "run_id: old\n").unwrap();
    let err = write_pause_sentinel_with(
        home.path(),
        "dev",
        "run-new",
        PauseMode::Graceful,
        &mut |tmp, _| {
            Err(tempfile::PersistError {
                error: std::io::Error::other("injected"),
                file: tmp,
            })
        },
    )
    .expect_err("persist failure must surface");
    assert!(format!("{err}").contains("injected"), "{err}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "run_id: old\n");
    assert!(leftover_tmp(home.path()).is_empty());
}

#[test]
fn persist_retries_a_denied_replace_until_it_succeeds() {
    let home = tempfile::tempdir().unwrap();
    save_dev(home.path());
    let target = target_in(home.path());
    let tmp = tempfile::NamedTempFile::new_in(target.parent().unwrap()).unwrap();
    let mut calls = 0;
    persist_with_retry(
        tmp,
        &target,
        true,
        Duration::from_secs(30),
        &mut |tmp, t| {
            calls += 1;
            if calls <= 3 {
                Err(denied(tmp))
            } else {
                tmp.persist(t).map(|_| ())
            }
        },
    )
    .expect("retry must reach the successful replace");
    assert_eq!(calls, 4);
    assert!(target.exists());
    assert!(leftover_tmp(home.path()).is_empty());
}

#[test]
fn persist_gives_up_when_the_retry_budget_is_spent() {
    let home = tempfile::tempdir().unwrap();
    save_dev(home.path());
    let target = target_in(home.path());
    let tmp = tempfile::NamedTempFile::new_in(target.parent().unwrap()).unwrap();
    let mut calls = 0;
    let err = persist_with_retry(tmp, &target, true, Duration::ZERO, &mut |tmp, _| {
        calls += 1;
        Err(denied(tmp))
    })
    .expect_err("an exhausted budget must fail");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(calls, 1, "a spent budget allows no retry");
    assert!(!target.exists());
    assert!(leftover_tmp(home.path()).is_empty(), "temp file dropped");
}

#[test]
fn persist_does_not_retry_off_windows_or_on_other_errors() {
    let home = tempfile::tempdir().unwrap();
    save_dev(home.path());
    let target = target_in(home.path());
    let dir = target.parent().unwrap();

    let mut calls = 0;
    let tmp = tempfile::NamedTempFile::new_in(dir).unwrap();
    persist_with_retry(
        tmp,
        &target,
        false,
        Duration::from_secs(30),
        &mut |tmp, _| {
            calls += 1;
            Err(denied(tmp))
        },
    )
    .expect_err("denied is final when retry is off");
    assert_eq!(calls, 1);

    let mut calls = 0;
    let tmp = tempfile::NamedTempFile::new_in(dir).unwrap();
    persist_with_retry(
        tmp,
        &target,
        true,
        Duration::from_secs(30),
        &mut |tmp, _| {
            calls += 1;
            Err(tempfile::PersistError {
                error: std::io::Error::other("disk full"),
                file: tmp,
            })
        },
    )
    .expect_err("a non-denied error is final");
    assert_eq!(calls, 1);
    assert!(leftover_tmp(home.path()).is_empty());
}

/// Is the sentinel lock taken by someone right now? Probes through a handle
/// of its own, which is how another process would see it: `flock` and
/// `LockFileEx` both refuse a second handle, in-process or not.
fn sentinel_lock_is_held(home: &Path) -> bool {
    use fs2::FileExt;
    let path = store::fleet_dir(home, "dev").join(control::PAUSED_LOCK_FILE);
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .unwrap();
    let held = f.try_lock_exclusive().is_err();
    if !held {
        f.unlock().unwrap();
    }
    held
}

/// #2828 cleanup question: a refused / stopped / finished pause must not
/// delete a sentinel another `pause` wrote, for another run or the same one.
#[test]
fn cleanup_removes_only_the_request_it_wrote() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    save_dev(h);
    let mine = write_pause_sentinel(h, "dev", "r1", PauseMode::Graceful).unwrap();

    let other_run = write_pause_sentinel(h, "dev", "r2", PauseMode::Graceful).unwrap();
    assert!(!control::remove_pause_if_unchanged(h, "dev", &mine));
    assert_eq!(control::pause_request(h, "dev"), Some(other_run));

    // A second `pause` of the same run is a new request, not this one.
    let same_run_again = write_pause_sentinel(h, "dev", "r1", PauseMode::Graceful).unwrap();
    assert_ne!(same_run_again, mine, "every request gets its own id");
    assert!(!control::remove_pause_if_unchanged(h, "dev", &mine));
    assert_eq!(
        control::pause_request(h, "dev"),
        Some(same_run_again.clone())
    );

    assert!(control::remove_pause_if_unchanged(
        h,
        "dev",
        &same_run_again
    ));
    assert_eq!(control::pause_request(h, "dev"), None);
    assert!(
        !control::remove_pause_if_unchanged(h, "dev", &same_run_again),
        "an already-gone sentinel is fine"
    );
}

/// The two halves of the cleanup race, each checked without timing: the
/// replace runs with the sentinel lock held, and so does cleanup's span from
/// its "still mine?" check to its remove. The lock is exclusive across
/// handles, so the two spans cannot overlap and no write lands in between.
#[test]
fn writes_and_cleanup_hold_the_sentinel_lock_across_their_critical_spans() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    save_dev(h);
    assert!(!sentinel_lock_is_held(h), "nothing holds it yet");

    let mut probed = false;
    let mine =
        write_pause_sentinel_with(h, "dev", "r1", PauseMode::Graceful, &mut |tmp, target| {
            assert!(sentinel_lock_is_held(h), "replace must run under the lock");
            probed = true;
            tmp.persist(target).map(|_| ())
        })
        .unwrap();
    assert!(probed, "persist seam ran");
    assert!(!sentinel_lock_is_held(h), "released after the write");

    let mut probed = false;
    assert!(control::remove_pause_if_unchanged_with(
        h,
        "dev",
        &mine,
        &mut || {
            assert!(
                sentinel_lock_is_held(h),
                "check-then-remove must run under the lock"
            );
            probed = true;
        }
    ));
    assert!(probed, "window hook ran");
    assert!(!sentinel_lock_is_held(h), "released after cleanup");
}

/// End to end, ordered by a channel instead of a sleep: a writer is staged
/// and on its way into the lock while cleanup sits between its check and its
/// remove. Cleanup removes its own request; the writer's newer one lands after
/// and survives.
#[test]
fn a_write_started_inside_cleanups_window_lands_after_it() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    save_dev(h);
    let mine = write_pause_sentinel(h, "dev", "r1", PauseMode::Graceful).unwrap();
    let (staged_tx, staged_rx) = std::sync::mpsc::channel();
    // The only sender moves into the writer, so a writer that panics before
    // it sends closes the channel and `recv` fails instead of hanging.
    let mut staged_tx = Some(staged_tx);
    std::thread::scope(|s| {
        let mut writer = None;
        let removed = control::remove_pause_if_unchanged_with(h, "dev", &mine, &mut || {
            let staged_tx = staged_tx.take().expect("hook runs once");
            writer = Some(s.spawn(move || {
                let (tmp, request) =
                    stage_pause_sentinel(h, "dev", "r2", PauseMode::Graceful).unwrap();
                staged_tx.send(()).unwrap();
                commit_pause_sentinel(h, "dev", tmp, &mut |t, p| t.persist(p).map(|_| ())).unwrap();
                request
            }));
            staged_rx.recv().expect("the writer staged its temp file");
            assert!(
                sentinel_lock_is_held(h),
                "cleanup holds the lock in its window"
            );
        });
        assert!(removed, "cleanup removed its own request");
        let newer = writer.expect("hook ran").join().unwrap();
        assert_eq!(
            control::pause_request(h, "dev"),
            Some(newer),
            "the newer request must survive the older one's cleanup"
        );
    });
    assert!(leftover_tmp(h).is_empty());
}

/// A retry never starts once the budget is spent: the sleep before it can
/// run up to the deadline, so the deadline is checked again after it.
#[test]
fn persist_does_not_retry_after_sleeping_past_the_deadline() {
    let home = tempfile::tempdir().unwrap();
    save_dev(home.path());
    let target = target_in(home.path());
    let tmp = tempfile::NamedTempFile::new_in(target.parent().unwrap()).unwrap();
    let mut calls = 0;
    // A budget no longer than one delay: the first sleep reaches the deadline.
    persist_with_retry(tmp, &target, true, PERSIST_RETRY_DELAY, &mut |tmp, _| {
        calls += 1;
        Err(denied(tmp))
    })
    .expect_err("an exhausted budget must fail");
    assert_eq!(calls, 1, "no attempt after the deadline");
    assert!(leftover_tmp(home.path()).is_empty(), "temp file dropped");
}

/// Mixed versions: a sentinel from a `mur` without `request_id` parses, but
/// two such requests for one run are indistinguishable, so the guarantee
/// needs every concurrent writer to be this version or later. A new request
/// is still never mistaken for a legacy one.
#[test]
fn a_legacy_sentinel_parses_and_never_matches_a_new_request() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    save_dev(h);
    let legacy = |run: &str| {
        std::fs::write(
            control::paused_path(h, "dev"),
            format!("run_id: {run}\nrequested_at: t\n"),
        )
        .unwrap();
        control::pause_request(h, "dev").unwrap()
    };
    let old = legacy("r1");
    assert_eq!(old.request_id, None);

    let newer = write_pause_sentinel(h, "dev", "r1", PauseMode::Graceful).unwrap();
    assert!(!control::remove_pause_if_unchanged(h, "dev", &old));
    assert_eq!(control::pause_request(h, "dev"), Some(newer.clone()));

    legacy("r1");
    assert!(!control::remove_pause_if_unchanged(h, "dev", &newer));
    // The documented limit: an old-format rewrite of the same run is
    // indistinguishable from the one read.
    assert!(control::remove_pause_if_unchanged(h, "dev", &old));
}

/// `stop` that cannot take the sentinel lock removes nothing and says so,
/// instead of deleting outside the lock.
#[test]
fn unconditional_removal_without_the_lock_removes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    save_dev(h);
    write_pause_sentinel(h, "dev", "r1", PauseMode::Graceful).unwrap();
    // A directory where the lock file goes: opening it to lock fails.
    let lock = store::fleet_dir(h, "dev").join(control::PAUSED_LOCK_FILE);
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    let err = control::remove_pause_unconditionally(h, "dev").unwrap_err();
    assert!(format!("{err:#}").contains("lock"), "{err:#}");
    assert!(
        control::paused_path(h, "dev").exists(),
        "kept without the lock"
    );
}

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
    // The sentinel itself is rewritten graceful...
    write_pause_sentinel(h, "dev", "r1", PauseMode::Graceful).unwrap();
    assert!(!control::pause_request(h, "dev").unwrap().now);
    // ...but the turns were already cancelled, so the run keeps the cancelling pause.
    assert_eq!(sig(), Some(HaltReason::PauseNow));
}

#[test]
fn graceful_waits_out_a_long_turn_and_now_stays_short() {
    // One member turn took 877 s; the old 120 s bound would time out on it.
    assert!(PauseMode::Graceful.wait() > Duration::from_secs(877));
    assert!(PauseMode::Now.wait() <= Duration::from_secs(120));
    assert_eq!(PauseMode::default(), PauseMode::Graceful);
}
