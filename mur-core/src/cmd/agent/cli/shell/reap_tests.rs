//! #2877: the claim on a child's pid is given up before the child is reaped,
//! a failed observation never costs the claim of a child that may live, and
//! no wait here is a sleep: every "it got there" is a handshake.

use std::os::unix::process::ExitStatusExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::oneshot;

use super::super::owned;
use super::super::run::{SIGKILL_NUM, alive, signal_group, spawn, spawn_argv};
use super::*;

/// Bound on every wait here, so a regression fails instead of hanging.
const LIMIT: Duration = Duration::from_secs(10);

/// Tight backoff so the retry tests run in milliseconds.
const FAST: Backoff = Backoff {
    attempts: 4,
    pace: Pace {
        initial: Duration::from_millis(1),
        max: Duration::from_millis(4),
    },
};

/// Far above any real pid, so these never collide with a live claim.
const N: u32 = 4_300_101;

/// A `Waiter` whose child drop records whether the claim was still held.
fn probed(waiter: &mut Waiter, claim: owned::OwnedPid) -> Arc<Mutex<Option<bool>>> {
    let held_at_drop = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&held_at_drop);
    waiter.on_child_drop(move || {
        *slot.lock().unwrap() = Some(owned::owns(claim));
    });
    held_at_drop
}

/// The window between the release and the reap. Here the claim is gone but
/// the child is still a zombie: it has exited, yet its number is taken, so
/// nothing else can have been given it, and a cancel through `while_owned`
/// is refused instead of signalling. With reap-then-release the child is
/// already reaped when the hook runs, so `has_exited` fails with ECHILD and
/// the claim is still held.
#[tokio::test]
async fn the_claim_is_released_before_the_child_is_reaped() {
    let waiter = spawn("exit 7", None).await.expect("spawn");
    let claim = waiter.claim();
    let pid = claim.pid();

    let mut seen = None;
    let status = tokio::time::timeout(
        LIMIT,
        waiter.wait_with(exited_unreaped, FAST, |p| {
            let mut signalled = false;
            let refused = owned::while_owned(claim, |_| signalled = true).is_none();
            seen = Some((
                p,
                // Not reaped yet: still waitable (`Err(ECHILD)` once reaped)
                // and still holding the number.
                has_exited(p).ok(),
                alive(p),
                owned::owns(claim),
                refused && !signalled,
            ));
        }),
    )
    .await
    .expect("child exits")
    .expect("wait");

    let (hook_pid, exited, held, still_claimed, cancel_refused) = seen.expect("hook ran");
    assert_eq!(hook_pid, pid);
    assert_eq!(exited, Some(true), "child was reaped before the hook ran");
    assert!(held, "pid was free while the claim was being given up");
    assert!(!still_claimed, "claim survived the release step");
    assert!(cancel_refused, "a cancel in the window still signalled");
    assert_eq!(status.code(), Some(7), "tokio still reaps the real status");
    assert_eq!(owned::while_owned(claim, |_| ()), None);
}

/// A child that is still running is not reported as exited.
#[tokio::test]
async fn a_running_child_is_not_reported_exited() {
    let waiter = spawn("sleep 30", None).await.expect("spawn");
    let claim = waiter.claim();
    let running = has_exited(claim.pid()).expect("waitid");
    assert!(signal_group(claim, libc::SIGKILL));
    let status = tokio::time::timeout(LIMIT, waiter.wait())
        .await
        .expect("killed child exits")
        .expect("wait");
    assert!(!running, "a live child read as exited");
    assert!(!status.success());
    assert!(!owned::owns(claim));
}

/// A failed observation says nothing about the child, so the claim stays
/// while it retries: the child (still running here) remains killable through
/// the claim, and the claim goes only once it has actually exited.
#[tokio::test]
async fn a_failed_observation_keeps_the_claim_and_retries() {
    let waiter = spawn("sleep 30", None).await.expect("spawn");
    let claim = waiter.claim();
    let attempts = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&attempts);
    let (reached_tx, reached_rx) = oneshot::channel::<()>();
    let (go_tx, go_rx) = oneshot::channel::<()>();
    let (mut reached_tx, mut go_rx) = (Some(reached_tx), Some(go_rx));
    let task = tokio::spawn(async move {
        let flaky = move |pid: u32| {
            let n = seen.fetch_add(1, Ordering::SeqCst);
            // The third attempt is the first that is allowed to work: it
            // stops here until the test has looked at the claim.
            let handshake = (n == 2).then(|| (reached_tx.take(), go_rx.take()));
            async move {
                if n < 2 {
                    return Err(std::io::Error::other("injected observation failure"));
                }
                if let Some((Some(reached), Some(go))) = handshake {
                    let _ = reached.send(());
                    let _ = go.await;
                }
                exited_unreaped(pid).await
            }
        };
        waiter.wait_with(flaky, FAST, |_| ()).await
    });
    tokio::time::timeout(LIMIT, reached_rx)
        .await
        .expect("retried")
        .expect("handshake");
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        3,
        "two failures, then the third"
    );
    assert!(
        owned::owns(claim),
        "claim dropped after a failed observation"
    );
    assert!(signal_group(claim, libc::SIGKILL));
    go_tx.send(()).expect("waiter alive");
    let status = tokio::time::timeout(LIMIT, task)
        .await
        .expect("killed child exits")
        .expect("join")
        .expect("wait");
    assert!(!status.success());
    assert!(!owned::owns(claim), "claim outlived the child");
}

/// If observing never works, the claim is still held while the child lives
/// (it stays killable) and goes only with a confirmed reap, which happens
/// inside the ownership lock via `try_wait`.
#[tokio::test]
async fn an_unobservable_child_keeps_its_claim_until_it_is_reaped() {
    let waiter = spawn("sleep 30", None).await.expect("spawn");
    let claim = waiter.claim();
    let attempts = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&attempts);
    let (last_tx, last_rx) = oneshot::channel::<()>();
    let mut last_tx = Some(last_tx);
    let task = tokio::spawn(async move {
        let broken = move |_: u32| {
            let n = seen.fetch_add(1, Ordering::SeqCst) + 1;
            // After the last failed attempt the waiter is in (or entering)
            // the `try_wait` fallback; the child is alive either way.
            if n == FAST.attempts
                && let Some(tx) = last_tx.take()
            {
                let _ = tx.send(());
            }
            async { Err::<(), _>(std::io::Error::other("injected observation failure")) }
        };
        waiter.wait_with(broken, FAST, |_| ()).await
    });
    tokio::time::timeout(LIMIT, last_rx)
        .await
        .expect("retries are bounded")
        .expect("handshake");
    assert_eq!(attempts.load(Ordering::SeqCst), FAST.attempts);
    assert!(
        owned::owns(claim),
        "claim dropped though the child is alive"
    );
    assert!(signal_group(claim, libc::SIGKILL));
    let status = tokio::time::timeout(LIMIT, task)
        .await
        .expect("killed child exits")
        .expect("join")
        .expect("wait");
    assert!(!status.success());
    assert!(!owned::owns(claim));
}

/// The fallback reap on a child that is already a zombie: confirmed by
/// `try_wait`, the claim is gone when it returns, and the status is real.
#[tokio::test]
async fn the_fallback_reaps_a_zombie_and_drops_the_claim() {
    let mut waiter = spawn("exit 7", None).await.expect("spawn");
    let claim = waiter.claim();
    let pid = claim.pid();
    tokio::time::timeout(LIMIT, exited_unreaped(pid))
        .await
        .expect("exits")
        .expect("observe");
    let status = tokio::time::timeout(
        LIMIT,
        waiter.reap_unconfirmed(FAST, |c| c.try_wait(), kill_group),
    )
    .await
    .expect("reaped")
    .expect("status");
    assert_eq!(status.code(), Some(7));
    assert!(!owned::owns(claim));
    assert!(waiter.released, "the waiter forgot the claim was settled");
    assert!(has_exited(pid).is_err(), "child was not actually reaped");
}

/// #3007: a `try_wait` that never stops failing no longer leaves the wait
/// pending forever. The retries are bounded; the group is killed while the
/// claim is still held (`signal_group` refuses an unowned claim, so a dead
/// child proves the claim was there at the kill), and only then is the claim
/// released and the wait failed. The fake `try_wait` runs under the
/// ownership lock, so it must not touch `owned` itself; it only proves the
/// lock is held and never reaps, leaving the killed child a zombie that
/// `has_exited` can still see.
#[tokio::test]
async fn a_persistent_try_wait_error_kills_under_the_claim_and_ends() {
    let mut waiter = spawn("sleep 30", None).await.expect("spawn");
    let claim = waiter.claim();
    let pid = claim.pid();
    let calls = Arc::new(AtomicUsize::new(0));
    let locked = Arc::new(AtomicUsize::new(0));
    let (n, l) = (Arc::clone(&calls), Arc::clone(&locked));
    let broken = move |_: &mut tokio::process::Child| {
        n.fetch_add(1, Ordering::SeqCst);
        if owned::is_locked() {
            l.fetch_add(1, Ordering::SeqCst);
        }
        Err(std::io::Error::other("injected try_wait failure"))
    };
    let err = tokio::time::timeout(LIMIT, waiter.reap_unconfirmed(FAST, broken, kill_group))
        .await
        .expect("a persistent try_wait error must not hang the wait")
        .expect_err("an unconfirmed reap is not a status");
    assert!(!is_echild(&err), "unexpected ECHILD: {err}");
    let calls = calls.load(Ordering::SeqCst);
    assert_eq!(calls, FAST.attempts, "retries are bounded");
    assert_eq!(
        locked.load(Ordering::SeqCst),
        calls,
        "a try_wait ran outside the lock"
    );
    // Wait for the exit the kill caused: delivery is not instant. A wait that
    // runs into `LIMIT` means nothing was killed.
    tokio::time::timeout(LIMIT, exited_unreaped(pid))
        .await
        .expect("the group was not killed while the claim was held")
        .expect("still our unreaped child");
    assert!(!owned::owns(claim), "claim kept after the group was killed");
    assert!(waiter.released, "the waiter forgot it released the claim");
    // #3027: the card must not pass this off as a job a signal ended.
    assert_eq!(
        super::super::run::end_of_wait(Err(err)),
        super::super::run::ShellEnd::Unconfirmed { killed: true }
    );
}

/// #3027: a refused kill (`EPERM`) is not reported as a kill. The claim is
/// still held when the kill is tried, and is kept when it is refused (#3007).
#[tokio::test]
async fn a_refused_kill_is_not_reported_as_killed() {
    let mut waiter = spawn("exec sleep 30", None).await.expect("spawn");
    let claim = waiter.claim();
    let mut tried = None;
    let err = waiter.give_up_unconfirmed(
        FAST.attempts,
        std::io::Error::other("injected try_wait failure"),
        |c| {
            tried = Some((c == claim, owned::owns(c)));
            false
        },
    );
    // Nothing was really signalled: end the child before asserting.
    waiter.child_mut().start_kill().expect("kill child");
    assert_eq!(tried, Some((true, true)));
    assert!(
        owned::owns(claim),
        "claim released although the kill was refused"
    );
    assert!(err.to_string().contains("could not be killed"), "{err}");
    assert_eq!(
        super::super::run::end_of_wait(Err(err)),
        super::super::run::ShellEnd::Unconfirmed { killed: false }
    );
}

/// #3041: a group that ended before the kill reads as success from
/// `signal_group`, so neither the error nor the card may credit the kill. The
/// answer is injected: a real `killpg` on a reaped number could hit a stranger.
#[tokio::test]
async fn a_group_already_gone_is_not_claimed_as_killed() {
    let mut waiter = spawn("exit 0", None).await.expect("spawn");
    let pid = waiter.claim().pid();
    tokio::time::timeout(LIMIT, exited_unreaped(pid))
        .await
        .expect("child exits")
        .expect("still our unreaped child");
    let err = waiter.give_up_unconfirmed(
        FAST.attempts,
        std::io::Error::other("injected try_wait failure"),
        |_| true,
    );
    assert!(
        err.to_string()
            .contains("process group killed or already gone:"),
        "{err}"
    );
    assert_eq!(
        super::super::run::end_of_wait(Err(err))
            .card_tail()
            .as_deref(),
        Some("[exit status unknown; process group killed or already gone]")
    );
}

/// #3027: only failures in a row count as a stall. Errors alternating with
/// "still running" add up to far more than the bound, yet the job is neither
/// killed nor given up, and its own exit code is reported.
#[tokio::test]
async fn a_running_answer_resets_the_failure_count() {
    let mut waiter = spawn("exit 7", None).await.expect("spawn");
    let claim = waiter.claim();
    let flaky_calls = 4 * FAST.attempts;
    let mut calls = 0usize;
    let flaky = move |child: &mut tokio::process::Child| {
        calls += 1;
        if calls > flaky_calls {
            child.try_wait()
        } else if calls.is_multiple_of(2) {
            Ok(None)
        } else {
            Err(std::io::Error::from_raw_os_error(libc::EIO))
        }
    };
    let status = tokio::time::timeout(LIMIT, waiter.reap_unconfirmed(FAST, flaky, kill_group))
        .await
        .expect("reaped")
        .expect("scattered errors must not end the wait");
    assert_eq!(status.code(), Some(7));
    assert!(!owned::owns(claim));
}

/// #3027: the reset restarts the count, it does not switch the bound off. A
/// run one short of the bound, one "still running", then failures for good:
/// the wait ends after a full new run of them.
#[tokio::test]
async fn a_stall_after_a_reset_still_gives_up() {
    let mut waiter = spawn("sleep 30", None).await.expect("spawn");
    let claim = waiter.claim();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let flaky = move |_: &mut tokio::process::Child| {
        if seen.fetch_add(1, Ordering::SeqCst) + 1 == FAST.attempts {
            Ok(None)
        } else {
            Err(std::io::Error::from_raw_os_error(libc::EIO))
        }
    };
    let err = tokio::time::timeout(LIMIT, waiter.reap_unconfirmed(FAST, flaky, kill_group))
        .await
        .expect("a stall after a reset must not hang the wait")
        .expect_err("an unconfirmed reap is not a status");
    assert_eq!(calls.load(Ordering::SeqCst), 2 * FAST.attempts);
    assert!(!owned::owns(claim));
    assert_eq!(
        super::super::run::end_of_wait(Err(err)),
        super::super::run::ShellEnd::Unconfirmed { killed: true }
    );
}

/// A group kill that is denied (EPERM for every member) must not release
/// the claim: the group may still be running. The wait still ends with an
/// error that says so, and `linger` then keeps the claim until a later kill
/// goes through, every kill attempt running under the live claim.
#[tokio::test]
async fn a_denied_kill_keeps_the_claim_until_a_kill_lands() {
    let mut waiter = spawn("sleep 30", None).await.expect("spawn");
    let claim = waiter.claim();
    let broken =
        |_: &mut tokio::process::Child| Err(std::io::Error::other("injected try_wait failure"));
    let err = tokio::time::timeout(LIMIT, waiter.reap_unconfirmed(FAST, broken, |_| false))
        .await
        .expect("a denied kill must not hang the wait")
        .expect_err("an unconfirmed reap is not a status");
    assert!(
        err.to_string().contains("could not be killed"),
        "misleading error: {err}"
    );
    assert!(
        owned::owns(claim),
        "claim released although the kill was denied"
    );
    assert!(
        !waiter.released,
        "the waiter claims a release that did not happen"
    );

    let attempts = Arc::new(AtomicUsize::new(0));
    let a = Arc::clone(&attempts);
    let kill = move |c: owned::OwnedPid| {
        assert!(owned::owns(c), "a kill ran without the claim");
        // Denied once more, then it lands.
        a.fetch_add(1, Ordering::SeqCst) >= 1 && kill_group(c)
    };
    tokio::time::timeout(LIMIT, waiter.linger(FAST.pace, broken, kill))
        .await
        .expect("linger never confirmed the kill");
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        2,
        "linger stopped before a kill landed"
    );
    assert!(!owned::owns(claim), "claim kept after the kill landed");
}

/// Only consecutive `try_wait` failures count toward the kill: an `Ok(None)`
/// between them (the child confirmed running) resets the count, so a long
/// job with scattered failures is reaped normally, never killed.
#[tokio::test]
async fn scattered_try_wait_failures_do_not_add_up_to_a_kill() {
    let mut waiter = spawn("exit 3", None).await.expect("spawn");
    let claim = waiter.claim();
    let calls = Arc::new(AtomicUsize::new(0));
    let n = Arc::clone(&calls);
    // Rounds of (attempts - 1) failures and one "still running", three times
    // over — far more failures in all than `attempts` — then the real reap.
    let round = FAST.attempts;
    let flaky = move |c: &mut tokio::process::Child| {
        let i = n.fetch_add(1, Ordering::SeqCst);
        if i >= 3 * round {
            return c.try_wait();
        }
        if i % round == round - 1 {
            Ok(None)
        } else {
            Err(std::io::Error::other("injected try_wait failure"))
        }
    };
    let status = tokio::time::timeout(
        LIMIT,
        waiter.reap_unconfirmed(FAST, flaky, |_| {
            panic!("scattered failures killed the group")
        }),
    )
    .await
    .expect("reaped")
    .expect("status");
    assert_eq!(status.code(), Some(3));
    assert!(!owned::owns(claim));
}

/// The fallback boundary: a cancel that races the reap is refused, because
/// the claim leaves the table in the same critical section as the reap. The
/// closure first proves, with a `try_lock` probe, that the reap really runs
/// under the ownership lock; the canceller is started inside it, so it can
/// only run its ownership check after the claim is gone.
#[tokio::test]
async fn a_cancel_racing_the_fallback_reap_is_refused() {
    let mut waiter = spawn("exit 0", None).await.expect("spawn");
    let claim = waiter.claim();
    let pid = claim.pid();
    tokio::time::timeout(LIMIT, exited_unreaped(pid))
        .await
        .expect("exits")
        .expect("observe");

    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let mut canceller = None;
    let reaped = owned::reap_and_release(
        claim,
        || {
            // The reap is inside the critical section: the table is locked.
            assert!(
                owned::is_locked(),
                "the reap ran outside the ownership lock"
            );
            let r = waiter.child_mut().try_wait();
            canceller = Some(std::thread::spawn(move || {
                started_tx.send(()).expect("test alive");
                let mut signalled = false;
                let refused = owned::while_owned(claim, |_| signalled = true).is_none();
                (refused, signalled)
            }));
            // The cancel has started (and, with the lock held here, can only
            // block on it) before the reap is allowed to finish. Bounded, so a
            // regression fails instead of hanging with the global lock held.
            started_rx.recv_timeout(LIMIT).expect("canceller started");
            r
        },
        is_echild,
    )
    .expect("try_wait")
    .expect("zombie reaped");
    let (refused, signalled) = canceller.expect("spawned").join().expect("canceller");

    assert_eq!(reaped.code(), Some(0));
    assert!(has_exited(pid).is_err(), "child was not actually reaped");
    assert!(refused && !signalled, "a cancel signalled a reaped child");
    assert!(!owned::owns(claim));
}

/// `reap_and_release` settles the claim only on a confirmed end, and never
/// someone else's claim.
#[test]
fn reap_and_release_settles_only_on_a_confirmed_end() {
    let still_running = || Ok(None);
    let reaped = || Ok(Some(std::process::ExitStatus::from_raw(0)));
    let other_error = || Err(std::io::Error::other("injected"));
    let echild = || Err(std::io::Error::from_raw_os_error(libc::ECHILD));

    let c = owned::claim(N);
    assert!(
        owned::reap_and_release(c, still_running, is_echild)
            .expect("ok")
            .is_none()
    );
    assert!(owned::owns(c), "released with the child still running");
    assert!(owned::reap_and_release(c, other_error, is_echild).is_err());
    assert!(owned::owns(c), "released on an unconfirmed error");
    assert!(
        owned::reap_and_release(c, echild, is_echild).is_err(),
        "ECHILD is still reported"
    );
    assert!(!owned::owns(c), "ECHILD means gone: the claim must go");

    let c = owned::claim(N + 1);
    assert!(
        owned::reap_and_release(c, reaped, is_echild)
            .expect("ok")
            .is_some()
    );
    assert!(!owned::owns(c));

    // A number recycled into another claim is not ours to drop.
    let old = owned::claim(N + 2);
    owned::release(old);
    let new = owned::claim(N + 2);
    let _ = owned::reap_and_release(old, reaped, is_echild);
    assert!(owned::owns(new), "stale reap dropped another claim");
    owned::release(new);
}

/// `ECHILD` is the one failure that means the child is not ours any more
/// (reaped elsewhere): there is nothing left to protect, so the claim goes.
#[tokio::test]
async fn echild_releases_the_claim() {
    let waiter = spawn("exit 0", None).await.expect("spawn");
    let claim = waiter.claim();
    let mut seen = None;
    let gone = |_: u32| async { Err::<(), _>(std::io::Error::from_raw_os_error(libc::ECHILD)) };
    tokio::time::timeout(
        LIMIT,
        waiter.wait_with(gone, FAST, |_| {
            seen = Some(owned::owns(claim));
        }),
    )
    .await
    .expect("child exits")
    .expect("wait");
    assert_eq!(seen, Some(false), "ECHILD did not release before the reap");
}

/// Without a `SIGCHLD` listener the exit is still noticed, by polling, and
/// the child is left unreaped for the release-then-reap order.
#[tokio::test]
async fn polling_stands_in_for_a_missing_sigchld_listener() {
    let mut waiter = spawn("exit 0", None).await.expect("spawn");
    let claim = waiter.claim();
    let pid = claim.pid();
    tokio::time::timeout(LIMIT, exited_unreaped_via(pid, None, FAST.pace))
        .await
        .expect("noticed")
        .expect("observe");
    assert!(
        has_exited(pid).expect("still waitable"),
        "reaped by polling"
    );
    assert!(owned::owns(claim), "polling is not the release");
    owned::release(claim);
    waiter.child_mut().wait().await.expect("reap");
}

/// The cap the docs claim is the cap the schedule reaches.
#[test]
fn the_observe_backoff_reaches_its_cap() {
    let b = OBSERVE_BACKOFF;
    let mut pause = b.pace.initial;
    let mut pauses = Vec::new();
    for _ in 1..b.attempts {
        pauses.push(pause.as_millis());
        pause = b.pace.grow(pause);
    }
    assert_eq!(pauses, [20, 40, 80, 160, 320, 500, 500]);
}

/// A waiter that is dropped without ever being polled (a task dropped before
/// its first poll) still gives up the claim, and before the child is dropped
/// and handed to tokio's orphan reaper.
#[tokio::test]
async fn an_unpolled_waiter_releases_before_the_child_is_dropped() {
    let mut waiter = spawn("sleep 30", None).await.expect("spawn");
    let claim = waiter.claim();
    let held_at_drop = probed(&mut waiter, claim);
    let never_polled = waiter.wait();
    assert!(owned::owns(claim), "released before anything ran");
    drop(never_polled);
    assert!(!owned::owns(claim), "an unpolled waiter leaked its claim");
    assert_eq!(
        *held_at_drop.lock().unwrap(),
        Some(false),
        "claim was still held when the child was dropped (and so reaped)"
    );
    assert_eq!(owned::while_owned(claim, |_| ()), None);
}

/// The waiter is a spawned task and can be dropped while parked in the
/// observation (runtime shutdown, abort). The claim must still be given up,
/// and before the child — owned by the waiter, `kill_on_drop` — is dropped.
#[tokio::test]
async fn an_aborted_waiter_releases_before_the_child_is_dropped() {
    let mut waiter = spawn("sleep 30", None).await.expect("spawn");
    let claim = waiter.claim();
    let held_at_drop = probed(&mut waiter, claim);
    let (parked_tx, parked_rx) = oneshot::channel::<()>();
    let mut parked_tx = Some(parked_tx);
    let task = tokio::spawn(async move {
        let park = move |_: u32| {
            let parked = parked_tx.take();
            async move {
                if let Some(tx) = parked {
                    let _ = tx.send(());
                }
                std::future::pending::<std::io::Result<()>>().await
            }
        };
        waiter.wait_with(park, FAST, |_| ()).await
    });
    // The waiter is now inside the observation, not merely scheduled.
    tokio::time::timeout(LIMIT, parked_rx)
        .await
        .expect("parked")
        .expect("handshake");
    assert!(owned::owns(claim), "released while the child still runs");
    task.abort();
    assert!(task.await.expect_err("aborted").is_cancelled());
    assert!(!owned::owns(claim), "a dropped waiter leaked its claim");
    assert_eq!(
        *held_at_drop.lock().unwrap(),
        Some(false),
        "claim was still held when the child was dropped (and so reaped)"
    );
    assert_eq!(owned::while_owned(claim, |_| ()), None);
}

/// A `Waiter` dropped while its child still runs kills the whole group, not
/// only the leader `kill_on_drop` reaches: once the claim is gone nothing
/// else (`ShellState`'s backstop included) may signal that group, so a
/// grandchild would otherwise outlive it.
///
/// Death is read from the stdout pipe the grandchild inherits, not from
/// `kill(pid, 0)`: a zombie no PID 1 has reaped yet still answers that, but it
/// holds no file descriptors, so EOF means every writer is really gone.
///
/// A red run deliberately leaves its `sleep 30` to time out on its own: a
/// cleanup `kill` by remembered pid could hit an unrelated process once that
/// pid is reaped and reused — the very hazard this module guards against.
#[tokio::test]
async fn a_dropped_waiter_kills_the_whole_group() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    // The grandchild prints its own pid and then becomes `sleep`, so the line
    // proves it is running and holds the pipe — `echo $!` from the parent
    // would only prove it was forked. Run `/bin/sh` explicitly, not `$SHELL`.
    let script = "/bin/sh -c 'echo $$; exec sleep 30' & wait".to_string();
    let mut waiter = spawn_argv(std::path::Path::new("/bin/sh"), &["-c".into(), script], &[])
        .await
        .expect("spawn");
    let claim = waiter.claim();
    let signals = waiter.observe_drop_signals();
    let mut lines = BufReader::new(waiter.take_stdout().expect("piped")).lines();
    let grandchild: i32 = tokio::time::timeout(LIMIT, lines.next_line())
        .await
        .expect("pid line")
        .expect("read")
        .expect("a line")
        .trim()
        .parse()
        .expect("a pid");

    // Parked in the observation, then aborted: the path a shutdown takes.
    let (parked_tx, parked_rx) = oneshot::channel::<()>();
    let mut parked_tx = Some(parked_tx);
    let task = tokio::spawn(async move {
        let park = move |_: u32| {
            let parked = parked_tx.take();
            async move {
                if let Some(tx) = parked {
                    let _ = tx.send(());
                }
                std::future::pending::<std::io::Result<()>>().await
            }
        };
        waiter.wait_with(park, FAST, |_| ()).await
    });
    tokio::time::timeout(LIMIT, parked_rx)
        .await
        .expect("parked")
        .expect("sent");
    task.abort();
    assert!(task.await.expect_err("aborted").is_cancelled());

    assert!(!owned::owns(claim), "the dropped waiter kept its claim");
    assert_eq!(
        *signals.lock().unwrap(),
        vec![SIGKILL_NUM],
        "drop must signal the live group exactly once"
    );
    let eof = tokio::time::timeout(LIMIT, lines.next_line())
        .await
        .unwrap_or_else(|_| {
            panic!("grandchild {grandchild} outlived the dropped waiter (pipe still open)")
        })
        .expect("read");
    assert_eq!(eof, None, "unexpected output after the pid line");
}

/// The normal path is untouched: a waiter whose exit was handled releases
/// first and so attempts no signal on drop — a group it no longer owns is
/// never signalled. Observed at the attempt, so an unconditional
/// `signal_group` (which the ownership check would merely swallow) fails here.
#[tokio::test]
async fn a_finished_waiter_signals_nothing_on_drop() {
    let mut waiter = spawn("exit 0", None).await.expect("spawn");
    let claim = waiter.claim();
    let signals = waiter.observe_drop_signals();
    let status = tokio::time::timeout(LIMIT, waiter.wait())
        .await
        .expect("exits")
        .expect("wait");
    assert!(status.success());
    assert!(!owned::owns(claim));
    assert!(
        signals.lock().unwrap().is_empty(),
        "a finished waiter signalled on drop: {:?}",
        signals.lock().unwrap()
    );
}

/// The `released` guard alone: the child is still running (`id()` is
/// `Some`), but the claim was already given up, so the group is no longer
/// ours and drop must not signal it.
#[tokio::test]
async fn a_released_waiter_signals_nothing_on_drop() {
    // `exec` so the shell becomes `sleep` itself: no forked grandchild can
    // outlive the test, and the direct child is the only process to clean up.
    let mut waiter = spawn("exec sleep 30", None).await.expect("spawn");
    let claim = waiter.claim();
    let signals = waiter.observe_drop_signals();
    waiter.release();
    assert!(!owned::owns(claim));
    // Kill through the Child handle (not by pid, not through the drop path):
    // the process is not left running for 30s, and since it is not waited
    // on, `id()` stays `Some` so only the `released` guard is under test.
    waiter.child_mut().start_kill().expect("kill child");
    assert!(waiter.child_mut().id().is_some(), "child already reaped");
    drop(waiter);
    assert!(
        signals.lock().unwrap().is_empty(),
        "a released waiter signalled on drop: {:?}",
        signals.lock().unwrap()
    );
}

/// The `id()` guard alone: the claim is still held, but the child was
/// already reaped behind the waiter's back, so its number may belong to
/// someone else and drop must not signal it — while still releasing.
#[tokio::test]
async fn a_reaped_but_unreleased_waiter_signals_nothing_on_drop() {
    let mut waiter = spawn("exit 0", None).await.expect("spawn");
    let claim = waiter.claim();
    let signals = waiter.observe_drop_signals();
    let status = tokio::time::timeout(LIMIT, waiter.child_mut().wait())
        .await
        .expect("exits")
        .expect("wait");
    assert!(status.success());
    assert!(waiter.child_mut().id().is_none(), "tokio did not reap");
    assert!(
        owned::owns(claim),
        "released without going through the waiter"
    );
    drop(waiter);
    assert!(!owned::owns(claim), "drop leaked the claim");
    assert!(
        signals.lock().unwrap().is_empty(),
        "a reaped waiter signalled on drop: {:?}",
        signals.lock().unwrap()
    );
}

#[path = "reap_linger_tests.rs"]
mod linger;
