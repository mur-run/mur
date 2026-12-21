//! Sentinel write / persist / lock tests for `mur fleet pause`, split out
//! of `pause_tests.rs` to keep it under the 800-line limit. Pure move.

use super::*;
use std::path::PathBuf;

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
                let (tmp, req) =
                    stage_pause_sentinel(h, "dev", id, PauseMode::Graceful).expect("stage");
                if !meet.wait(1) {
                    return;
                }
                seen.fetch_max(leftover_tmp(h).len(), std::sync::atomic::Ordering::SeqCst);
                if !meet.wait(2) {
                    return;
                }
                commit_pause_sentinel(h, "dev", tmp, req, &mut |t, p| t.persist(p).map(|_| ()))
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
                commit_pause_sentinel(h, "dev", tmp, request, &mut |t, p| t.persist(p).map(|_| ()))
                    .unwrap()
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
