//! #3007: the claim outlives a denied kill on every path — the wait's
//! fallback, the detached `linger`, and `Drop` — and goes only with a
//! confirmed reap or a kill that landed.

use std::os::unix::process::ExitStatusExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::AsyncReadExt;
use tokio::sync::oneshot;

use super::*;

/// The production wiring, end to end: `wait` gives up observing, the
/// fallback's kill is denied, the wait ends with that error, and the
/// `Waiter` is handed to a detached `linger` that keeps the claim until a
/// later kill lands. Breaking the `tokio::spawn` or the `!released` check in
/// `wait_fallback` leaves the claim held forever and fails here.
#[tokio::test]
async fn a_denied_kill_in_wait_lingers_until_a_kill_lands() {
    let waiter = spawn("sleep 30", None).await.expect("spawn");
    let claim = waiter.claim();
    let pid = claim.pid();
    let never =
        |_: u32| async { Err::<(), _>(std::io::Error::other("injected observation failure")) };
    let broken =
        |_: &mut tokio::process::Child| Err(std::io::Error::other("injected try_wait failure"));
    let kills = Arc::new(AtomicUsize::new(0));
    let k = Arc::clone(&kills);
    let (landed_tx, landed_rx) = oneshot::channel::<()>();
    let mut landed_tx = Some(landed_tx);
    let kill = move |c: owned::OwnedPid| {
        assert!(owned::owns(c), "a kill ran without the claim");
        // Denied in the fallback and once in linger, then it lands.
        if k.fetch_add(1, Ordering::SeqCst) < 2 {
            return GroupKill::Denied;
        }
        let landed = kill_group(c);
        if let Some(tx) = landed_tx.take() {
            let _ = tx.send(());
        }
        landed
    };
    let err = tokio::time::timeout(
        LIMIT,
        waiter.wait_fallback(never, FAST, |_| (), broken, kill, FAST.pace),
    )
    .await
    .expect("a denied kill must not hang the wait")
    .expect_err("an unconfirmed reap is not a status");
    assert!(
        err.to_string().contains("could not be killed"),
        "misleading error: {err}"
    );
    // The card must say the group may still be running, not that it was killed.
    assert_eq!(
        end_of_wait(Err(err)),
        ShellEnd::Unconfirmed {
            kill: GroupKill::Denied
        }
    );
    assert!(
        owned::owns(claim),
        "claim released although the kill was denied"
    );

    tokio::time::timeout(LIMIT, landed_rx)
        .await
        .expect("no lingering task took over the waiter")
        .expect("handshake");
    // The release follows the kill in the same task; give it its turn.
    tokio::time::timeout(LIMIT, async {
        while owned::owns(claim) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("claim kept after the kill landed");
    assert_eq!(kills.load(Ordering::SeqCst), 3);
    // Dead: a zombie, or already reaped by tokio once linger dropped it.
    let end = tokio::time::timeout(LIMIT, exited_unreaped(pid))
        .await
        .expect("the group was not killed");
    assert!(
        end.is_ok() || end.as_ref().is_err_and(is_echild),
        "unexpected wait error: {end:?}"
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
    let err = tokio::time::timeout(
        LIMIT,
        waiter.reap_unconfirmed(FAST, broken, |_| GroupKill::Denied),
    )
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
        if a.fetch_add(1, Ordering::SeqCst) == 0 {
            return GroupKill::Denied;
        }
        kill_group(c)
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

/// `linger` also ends on a confirmed reap: once `try_wait` works again the
/// child is reaped under the lock and the claim goes with it, no kill sent.
#[tokio::test]
async fn linger_ends_when_the_reap_is_confirmed() {
    let mut waiter = spawn("exit 5", None).await.expect("spawn");
    let claim = waiter.claim();
    tokio::time::timeout(LIMIT, exited_unreaped(claim.pid()))
        .await
        .expect("exits")
        .expect("observe");
    let calls = Arc::new(AtomicUsize::new(0));
    let n = Arc::clone(&calls);
    let flaky = move |c: &mut tokio::process::Child| {
        if n.fetch_add(1, Ordering::SeqCst) < 2 {
            Err(std::io::Error::other("injected try_wait failure"))
        } else {
            c.try_wait()
        }
    };
    let kills = Arc::new(AtomicUsize::new(0));
    let k = Arc::clone(&kills);
    let denied = move |_: owned::OwnedPid| {
        k.fetch_add(1, Ordering::SeqCst);
        GroupKill::Denied
    };
    let signals = waiter.observe_drop_signals();
    tokio::time::timeout(LIMIT, waiter.linger(FAST.pace, flaky, denied))
        .await
        .expect("linger never saw the reap");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        kills.load(Ordering::SeqCst),
        2,
        "a kill after each failed reap"
    );
    assert!(!owned::owns(claim), "claim kept after the reap");
    assert!(
        signals.lock().unwrap().is_empty(),
        "a reaped waiter signalled on drop"
    );
}

/// A lingering waiter dropped mid-way (runtime shutdown) hands over to
/// `Drop`, which kills the group under the claim and only then releases.
#[tokio::test]
async fn a_dropped_linger_kills_the_group_then_releases() {
    let mut waiter = spawn("sleep 30", None).await.expect("spawn");
    let claim = waiter.claim();
    let pid = claim.pid();
    let signals = waiter.observe_drop_signals();
    let (denied_tx, denied_rx) = oneshot::channel::<()>();
    let mut denied_tx = Some(denied_tx);
    let deny = move |_: owned::OwnedPid| {
        if let Some(tx) = denied_tx.take() {
            let _ = tx.send(());
        }
        GroupKill::Denied
    };
    let broken =
        |_: &mut tokio::process::Child| Err(std::io::Error::other("injected try_wait failure"));
    let task = tokio::spawn(waiter.linger(FAST.pace, broken, deny));
    tokio::time::timeout(LIMIT, denied_rx)
        .await
        .expect("linger never tried a kill")
        .expect("handshake");
    assert!(owned::owns(claim), "linger released on a denied kill");
    task.abort();
    assert!(task.await.expect_err("aborted").is_cancelled());
    assert_eq!(*signals.lock().unwrap(), vec![SIGKILL_NUM]);
    assert!(
        !owned::owns(claim),
        "claim kept after drop killed the group"
    );
    // The killed child is reaped by tokio's orphan reaper now, so only check
    // that it died: a reaped or zombie pid is no longer running.
    tokio::time::timeout(LIMIT, async {
        while alive(pid) {
            match has_exited(pid) {
                Ok(true) => break,
                Err(e) if is_echild(&e) => break,
                Ok(false) => {}
                Err(e) => panic!("could not check the child: {e}"),
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the group outlived the dropped waiter");
}

/// #3007 on the drop path, with a runtime: a denied kill keeps the claim,
/// closes the pipes, and hands the child to `linger`, which reaps it once it
/// exits and only then releases. `yes` never exits on its own; it ends only
/// because its stdout was closed, so this also proves the pipes are shut.
#[tokio::test]
async fn a_denied_kill_on_drop_hands_off_and_reaps_once_it_exits() {
    let mut waiter = spawn("yes", None).await.expect("spawn");
    let claim = waiter.claim();
    let pid = claim.pid();
    // `yes` really runs: without this a shell that failed to start it would
    // exit by itself and prove nothing about the pipes.
    let mut first = [0u8; 2];
    let out = waiter.child_mut().stdout.as_mut().expect("piped");
    tokio::time::timeout(LIMIT, out.read_exact(&mut first))
        .await
        .expect("`yes` writes")
        .expect("read");
    assert_eq!(&first, b"y\n");
    let signals = waiter.observe_drop_signals();
    let child_dropped = Arc::new(AtomicUsize::new(0));
    let d = Arc::clone(&child_dropped);
    waiter.on_child_drop(move || {
        d.fetch_add(1, Ordering::SeqCst);
    });
    waiter.deny_drop_kill();
    drop(waiter);
    assert_eq!(*signals.lock().unwrap(), vec![SIGKILL_NUM]);
    assert!(
        owned::owns(claim),
        "claim released although the kill was denied"
    );
    assert_eq!(
        child_dropped.load(Ordering::SeqCst),
        0,
        "hook ran on hand-off"
    );
    tokio::time::timeout(LIMIT, async {
        while owned::owns(claim) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the handed-off child was never reaped (pipes left open?)");
    assert!(
        has_exited(pid).is_err_and(|e| is_echild(&e)),
        "released before the reap"
    );
}

/// A waiter whose hand-off is already spent (the `linger` task itself was
/// dropped, e.g. at shutdown) does not hand off again: it keeps the claim
/// and leaves the child unreaped.
#[tokio::test]
async fn a_spent_hand_off_is_not_repeated() {
    let mut waiter = spawn("sleep 30", None).await.expect("spawn");
    let claim = waiter.claim();
    let leaked = Leaked(claim);
    let hand_offs = Arc::clone(&waiter.hand_offs);
    waiter.handed_off = true;
    waiter.deny_drop_kill();
    drop(waiter);
    assert_eq!(hand_offs.load(Ordering::SeqCst), 0, "handed off again");
    assert!(owned::owns(claim), "a spent hand-off released the claim");
    assert_eq!(
        has_exited(claim.pid()).ok(),
        Some(false),
        "child no longer ours"
    );
    leaked.kill_and_reap();
}

/// The heir carries the spent flag: a runtime shut down before it ever polled
/// the `linger` task drops the heir, which must not hand off a second time.
#[test]
fn a_shutdown_before_the_first_poll_does_not_hand_off_again() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let (leaked, hand_offs) = rt.block_on(async {
        let mut waiter = spawn("sleep 30", None).await.expect("spawn");
        waiter.deny_drop_kill();
        let seen = (Leaked(waiter.claim()), Arc::clone(&waiter.hand_offs));
        drop(waiter);
        seen
    });
    assert_eq!(hand_offs.load(Ordering::SeqCst), 1, "never handed off");
    // Entered, so a second hand-off would find a runtime to spawn on.
    let handle = rt.handle().clone();
    let entered = handle.enter();
    drop(rt);
    drop(entered);
    assert_eq!(hand_offs.load(Ordering::SeqCst), 1, "handed off again");
    assert!(owned::owns(leaked.0), "claim released without a kill");
    leaked.kill_and_reap();
}

/// The same shutdown, but for the `linger` task that `wait_fallback` spawns:
/// it spends the hand-off itself, so dropping that task unpolled must not
/// hand off either.
#[test]
fn a_shutdown_before_the_wait_linger_is_polled_does_not_hand_off() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let kills = Arc::new(AtomicUsize::new(0));
    let k = Arc::clone(&kills);
    let (leaked, hand_offs) = rt.block_on(async {
        let mut waiter = spawn("sleep 30", None).await.expect("spawn");
        waiter.deny_drop_kill();
        let seen = (Leaked(waiter.claim()), Arc::clone(&waiter.hand_offs));
        let never =
            |_: u32| async { Err::<(), _>(std::io::Error::other("injected observation failure")) };
        let broken =
            |_: &mut tokio::process::Child| Err(std::io::Error::other("injected try_wait failure"));
        let denied = move |_: owned::OwnedPid| {
            k.fetch_add(1, Ordering::SeqCst);
            GroupKill::Denied
        };
        tokio::time::timeout(
            LIMIT,
            waiter.wait_fallback(never, FAST, |_| (), broken, denied, FAST.pace),
        )
        .await
        .expect("a denied kill must not hang the wait")
        .expect_err("an unconfirmed reap is not a status");
        seen
    });
    // One kill, from the fallback: `linger` was spawned but never polled.
    assert_eq!(kills.load(Ordering::SeqCst), 1, "linger already ran");
    // Entered, so a hand-off from `Drop` would find a runtime to spawn on.
    let handle = rt.handle().clone();
    let entered = handle.enter();
    drop(rt);
    drop(entered);
    assert_eq!(hand_offs.load(Ordering::SeqCst), 0, "handed off again");
    assert!(owned::owns(leaked.0), "claim released without a kill");
    leaked.kill_and_reap();
}

/// #3007 on the drop path with no runtime to reap: the claim is kept and
/// the child is not dropped (so nothing reaps it and frees the number). The
/// child is still ours and can be killed through the claim.
#[test]
fn a_denied_kill_on_drop_without_a_runtime_keeps_the_claim() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let mut waiter = rt.block_on(spawn("sleep 30", None)).expect("spawn");
    let claim = waiter.claim();
    let leaked = Leaked(claim);
    let pid = claim.pid();
    let signals = waiter.observe_drop_signals();
    let child_dropped = Arc::new(AtomicUsize::new(0));
    let d = Arc::clone(&child_dropped);
    waiter.on_child_drop(move || {
        d.fetch_add(1, Ordering::SeqCst);
    });
    waiter.deny_drop_kill();
    drop(waiter); // outside `block_on`: no runtime context here
    assert_eq!(
        *signals.lock().unwrap(),
        vec![SIGKILL_NUM],
        "drop never tried the kill"
    );
    assert!(
        owned::owns(claim),
        "claim released although the kill was denied"
    );
    assert_eq!(
        child_dropped.load(Ordering::SeqCst),
        0,
        "the child was dropped"
    );
    assert_eq!(has_exited(pid).ok(), Some(false), "child no longer ours");
    leaked.kill_and_reap();
}

/// A child the test expects `Drop` to leak. A failing assertion must not leave
/// it running, so dropping this ends it too.
struct Leaked(owned::OwnedPid);

impl Leaked {
    /// Clean up through the claim the test just proved valid.
    fn kill_and_reap(self) {
        let claim = self.0;
        assert!(signal_group(claim, libc::SIGKILL));
        let reaped = owned::reap_and_release(claim, || wait_blocking(claim.pid()), is_echild);
        // Reaped or gone: the number is free, so disarm the backstop before
        // any assertion can fail and run it on whoever holds the number next.
        if reaped.as_ref().map_or_else(is_echild, |_| true) {
            std::mem::forget(self);
        }
        assert!(reaped.expect("reap").is_some());
        assert!(!owned::owns(claim));
    }
}

impl Drop for Leaked {
    /// The test failed, so the claim may be gone: go by the kernel's answer,
    /// and never panic while unwinding. Best effort: the query and the kill
    /// are separate calls, so a reap landing between them is not caught.
    fn drop(&mut self) {
        let pid = self.0.pid();
        if has_exited(pid).is_ok() {
            // SAFETY: `pid` is still our unreaped child, spawned as its own
            // group leader, so it is also the group id.
            unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
            let _ = wait_blocking(pid);
        }
        owned::release(self.0);
    }
}

/// Reap our own, already killed child.
fn wait_blocking(pid: u32) -> std::io::Result<Option<std::process::ExitStatus>> {
    let mut st = 0;
    // SAFETY: plain blocking waitpid on our own child with a valid out-pointer.
    match unsafe { libc::waitpid(pid as libc::pid_t, &mut st, 0) } {
        -1 => Err(std::io::Error::last_os_error()),
        _ => Ok(Some(std::process::ExitStatus::from_raw(st))),
    }
}
