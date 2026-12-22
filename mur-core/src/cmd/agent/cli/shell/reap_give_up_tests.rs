//! #3007, #3027, #3041: when `try_wait` keeps failing, the wait gives up. Only
//! failures in a row count, the kill runs under the claim, and the error says
//! no more than the kill's answer does.

use super::*;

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
        super::super::super::run::end_of_wait(Err(err)),
        super::super::super::run::ShellEnd::Unconfirmed { killed: true }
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
        super::super::super::run::end_of_wait(Err(err)),
        super::super::super::run::ShellEnd::Unconfirmed { killed: false }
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
        super::super::super::run::end_of_wait(Err(err))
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
        super::super::super::run::end_of_wait(Err(err)),
        super::super::super::run::ShellEnd::Unconfirmed { killed: true }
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
