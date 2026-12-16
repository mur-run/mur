//! #2850: a hard kill that `signal_group` could not confirm must leave the pid
//! reachable, so a later `cancel` and `Drop for ShellState` retry it.
//!
//! The signaller is injected, so these run identically on every platform —
//! the failure they model (an unconfirmed `taskkill`) cannot be provoked on
//! Unix with a real process.

use super::*;

/// pid and signal of every call, in order.
type Calls = Vec<(OwnedPid, i32)>;

/// pid 0 is never delivered by the real `signal_group` (it returns early), so
/// a test that ends with the pid still in the slot cannot make the real
/// `Drop` signal an unrelated process group. The injected signaller records
/// the pid whatever it is.
const PID: OwnedPid = OwnedPid::unowned(0);

fn running() -> ShellState {
    let mut s = ShellState::default();
    let (tx, rx) = oneshot::channel();
    // The receiver must outlive the call or `Running` is already a dead end.
    std::mem::forget(rx);
    s.begin(PID, tx).expect("idle slot accepts a command");
    s
}

fn signaller(calls: &mut Calls, confirmed: bool) -> impl FnMut(OwnedPid, i32) -> bool + '_ {
    move |pid, sig| {
        calls.push((pid, sig));
        confirmed
    }
}

const TERM_KILL: [(OwnedPid, i32); 2] = [(PID, SIGTERM_NUM), (PID, SIGKILL_NUM)];

#[test]
fn confirmed_hard_cancel_leaves_the_slot_idle() {
    let mut s = running();
    let mut calls = Calls::new();
    assert!(cancel_with(&mut s, true, signaller(&mut calls, true)));
    assert!(s.is_idle(), "a confirmed kill has nothing left to retry");
    assert_eq!(s.slot.pid(), None);
    assert_eq!(calls, TERM_KILL);

    // No double kill: a later hard cancel and the drop backstop find nothing.
    let mut later = Calls::new();
    assert!(!cancel_with(&mut s, true, signaller(&mut later, true)));
    s.kill_remaining(signaller(&mut later, true));
    assert!(later.is_empty(), "idle slot must not be signalled again");
}

#[test]
fn unconfirmed_hard_cancel_keeps_the_pid_for_the_next_cancel() {
    let mut s = running();
    let mut first = Calls::new();
    assert!(cancel_with(&mut s, true, signaller(&mut first, false)));
    assert_eq!(first, TERM_KILL, "the kill was attempted");
    assert!(
        !s.is_idle(),
        "an unconfirmed kill must not forget the process"
    );
    assert!(!s.is_running(), "the card is already finalised");
    assert_eq!(s.slot.pid(), Some(PID));

    let mut retry = Calls::new();
    assert!(
        cancel_with(&mut s, true, signaller(&mut retry, true)),
        "the retry found something to stop"
    );
    assert_eq!(retry, TERM_KILL);
    assert!(s.is_idle(), "the retry was confirmed, so the slot clears");
}

#[test]
fn unconfirmed_hard_cancel_keeps_failing_until_confirmed() {
    let mut s = running();
    for _ in 0..3 {
        let mut calls = Calls::new();
        assert!(cancel_with(&mut s, true, signaller(&mut calls, false)));
        assert_eq!(calls, TERM_KILL);
        assert_eq!(s.slot.pid(), Some(PID));
    }
}

#[test]
fn unconfirmed_kill_of_a_cancelling_slot_stays_retryable() {
    let mut s = running();
    let mut soft = Calls::new();
    assert!(cancel_with(&mut s, false, signaller(&mut soft, true)));
    assert!(soft.is_empty(), "soft cancel signals through the task");
    assert_eq!(s.slot.pid(), Some(PID));

    let mut hard = Calls::new();
    assert!(cancel_with(&mut s, true, signaller(&mut hard, false)));
    assert_eq!(hard, TERM_KILL);
    assert_eq!(s.slot.pid(), Some(PID), "Cancelling survives a failed kill");
}

#[test]
fn drop_backstop_retries_an_unconfirmed_kill() {
    let mut s = running();
    let mut first = Calls::new();
    cancel_with(&mut s, true, signaller(&mut first, false));
    assert_eq!(s.slot.pid(), Some(PID));

    // `Drop` is `kill_remaining(signal_group)`; run the same body with a
    // recorder. A slot left Idle by the old code would record nothing here.
    let mut backstop = Calls::new();
    s.kill_remaining(signaller(&mut backstop, true));
    assert_eq!(
        backstop, TERM_KILL,
        "Drop must signal the stranded pid again"
    );
    assert!(s.is_idle());
}

#[test]
fn done_still_clears_an_unconfirmed_slot() {
    let mut s = running();
    let gen_id = s.slot.gen_id().expect("running slot has a generation");
    cancel_with(&mut s, true, |_, _| false);
    assert_eq!(s.slot.pid(), Some(PID));

    // The task reporting the child gone ends the retry obligation.
    s.done(gen_id);
    assert!(s.is_idle());
}

#[test]
fn kill_group_with_reports_the_kill_not_the_term() {
    // Tell TERM from KILL by call order, not by signal number: on Windows
    // both constants are 0, so comparing `sig` cannot separate them.
    let mut n = 0;
    let mut term_fails_kill_ok = |_pid: OwnedPid, _sig: i32| {
        n += 1;
        n == 2
    };
    assert!(kill_group_with(PID, &mut term_fails_kill_ok));
    let mut n = 0;
    let mut term_ok_kill_fails = |_pid: OwnedPid, _sig: i32| {
        n += 1;
        n == 1
    };
    assert!(!kill_group_with(PID, &mut term_ok_kill_fails));
}
