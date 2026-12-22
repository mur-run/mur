//! Which process groups murmur may signal (#2851, #2872).
//!
//! A pid is a number, not an identity: once the child is reaped the OS may
//! hand it to an unrelated process, yet the slot and the job table keep the
//! number until the UI handles `ShellDone`. A quit, `/kill` or `Drop` in that
//! gap would signal a group murmur no longer owns — on Windows
//! `taskkill /F /T` would take a stranger's whole tree.
//!
//! So every spawn claims its pid and gets back an [`OwnedPid`]: the number
//! plus a token unique to that spawn. The table maps pid → token, and a
//! signal is delivered only through [`while_owned_unless_gone`] (or its plain
//! form, `while_owned`), which compares the token
//! and keeps the table locked until the signal is out. That closes both gaps
//! #2872 records:
//!
//! - **check-then-signal**: the release that follows a reap takes the same
//!   lock, so it cannot slip between the ownership check and the signal;
//! - **cross-job attribution**: a stale handle whose number was recycled into
//!   a later job carries the old token, so it matches nothing.
//!
//! The lock alone cannot cover the OS: a claim released only after the
//! child is reaped would leave a moment where the number is free for a
//! stranger yet still reads as ours. So the waiter orders the two (see
//! `super::reap`, #2877):
//!
//! - **Unix, exit observed**: it observes the exit with `WNOWAIT`, releases,
//!   then reaps. The release happens while the unreaped zombie still holds
//!   the number.
//! - **Unix, exit not observable**: it reaps with a non-blocking `try_wait`
//!   inside [`reap_and_release`], so the reap and the claim's removal are one
//!   critical section — a cancel sees either a live claim on a child not yet
//!   reaped, or no claim, never a live claim on a reaped child.
//! - **Unix, waiter dropped**: `Drop` kills the group, releases, then drops
//!   the `Child`. If the kill is denied it keeps the claim.
//! - **Windows**: reap, then release; nothing here keeps the number held
//!   across that release (see `super::reap`). That window is accepted.
//!
//! On Unix this closes the gap, under one assumption: the `Waiter` is the
//! child's only reaper. Nothing else may `waitpid` it (or `waitpid(-1)`), and
//! `SIGCHLD` must not be ignored; if one does, the child can be reaped
//! behind the claim's back. `signal_group` therefore asks the kernel before
//! each signal; on `ECHILD` it refuses and gives up the claim under the same
//! lock, so no later signal can use it (#3021). That is a backstop, not proof
//! of identity; `leader_reaped_elsewhere` lists what it misses. (A child
//! refused a slot is released after its reap, but no cancel ever holds its
//! handle; see `super::refuse`.)

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Token 0 is never handed out, so [`OwnedPid::unowned`] matches nothing.
const NO_TOKEN: u64 = 0;

static OWNED: Mutex<BTreeMap<u32, u64>> = Mutex::new(BTreeMap::new());
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(NO_TOKEN + 1);

/// A spawned child's pid together with the claim that made it ours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnedPid {
    pid: u32,
    token: u64,
}

impl OwnedPid {
    /// A handle murmur never claimed: signalling it is always refused. pid 0
    /// stands for "no real process" in state-machine tests.
    pub const fn unowned(pid: u32) -> Self {
        Self {
            pid,
            token: NO_TOKEN,
        }
    }

    /// The bare number, for probing and display — never for signalling.
    pub const fn pid(self) -> u32 {
        self.pid
    }
}

fn table() -> MutexGuard<'static, BTreeMap<u32, u64>> {
    // A poisoned table is still a valid table: nothing here leaves it
    // half-edited.
    OWNED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Claim `pid` for a child just spawned. A stale entry for the same number
/// (normally its owner's release has run; if the previous child was reaped
/// by something other than its `Waiter`, or a test skipped it, it has not) is
/// replaced: the number now names this child.
pub(super) fn claim(pid: u32) -> OwnedPid {
    let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    table().insert(pid, token);
    OwnedPid { pid, token }
}

/// Give up `owned`. A no-op when the number has since been claimed by
/// another spawn: that claim is not ours to drop.
pub(super) fn release(owned: OwnedPid) {
    let mut t = table();
    if t.get(&owned.pid) == Some(&owned.token) {
        t.remove(&owned.pid);
    }
}

/// Reap through `try_wait` and give up `owned` in one critical section.
///
/// `try_wait` must not block (it runs with the table locked), and neither
/// closure may call back into this module. The claim is removed before the lock is
/// released when the child is confirmed reaped (`Ok(Some(_))`) or when
/// `gone(&err)` says the error means the child no longer exists (`ECHILD`):
/// a cancel through [`while_owned_unless_gone`] therefore sees either a live claim on a
/// child that is not reaped yet, or no claim — never a live claim on a reaped
/// child. `Ok(None)` (still running) and any other error leave the claim in
/// place: the child's state is unconfirmed, so it must stay signalable. The
/// caller retries, pausing outside the lock. Only the claim `owned` is
/// removed; a number since claimed by another spawn is left alone.
#[cfg(unix)]
pub(super) fn reap_and_release(
    owned: OwnedPid,
    try_wait: impl FnOnce() -> std::io::Result<Option<std::process::ExitStatus>>,
    gone: impl FnOnce(&std::io::Error) -> bool,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let mut t = table();
    let result = try_wait();
    let settled = match &result {
        Ok(status) => status.is_some(),
        Err(e) => gone(e),
    };
    if settled && t.get(&owned.pid) == Some(&owned.token) {
        t.remove(&owned.pid);
    }
    result
}

/// Test-only: is the table locked right now? Called from inside a
/// [`reap_and_release`] closure it proves the closure runs under the lock.
/// `try_lock` answers `WouldBlock` for a lock held by the calling thread too.
#[cfg(all(test, unix))]
pub(super) fn is_locked() -> bool {
    matches!(OWNED.try_lock(), Err(std::sync::TryLockError::WouldBlock))
}

/// Whether `owned` is still a live claim: spawned by us and not yet released.
pub(super) fn owns(owned: OwnedPid) -> bool {
    table().get(&owned.pid) == Some(&owned.token)
}

/// Run `f` on the pid only while `owned` is still a live claim, holding the
/// table locked until `f` returns so no release can interleave. `None` when
/// the claim is gone. [`while_owned_unless_gone`] without the `gone` check;
/// the same rule against calling back into this module applies.
#[cfg(any(not(unix), test))]
pub(super) fn while_owned<R>(owned: OwnedPid, f: impl FnOnce(u32) -> R) -> Option<R> {
    while_owned_unless_gone(owned, f, |_| false)
}

/// Run `f` on the pid only while `owned` is still a live claim, for an `f` that
/// can find out the number is no longer ours. `None` when the claim is gone;
/// neither closure runs then. When `gone(&result)` says the number is not ours,
/// the claim is removed before the lock is released, so a later signal through
/// the same handle cannot reach whoever holds the number by then (#3021).
///
/// Both `f` and `gone` run with the table locked, so neither may call back
/// into this module: that would deadlock.
pub(super) fn while_owned_unless_gone<R>(
    owned: OwnedPid,
    f: impl FnOnce(u32) -> R,
    gone: impl FnOnce(&R) -> bool,
) -> Option<R> {
    let mut t = table();
    if owned.token == NO_TOKEN || t.get(&owned.pid) != Some(&owned.token) {
        return None;
    }
    let result = f(owned.pid);
    if gone(&result) {
        t.remove(&owned.pid);
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Far above any real pid, so these never collide with a live claim.
    const N: u32 = 4_300_001;

    #[test]
    fn a_recycled_number_does_not_carry_the_old_claim() {
        let a = claim(N);
        release(a);
        let b = claim(N);
        assert!(!owns(a), "stale handle still owns the recycled number");
        assert!(owns(b));
        assert_eq!(while_owned(a, |_| ()), None, "stale handle was let through");
        assert_eq!(while_owned(b, |p| p), Some(N));
        // A late release from the stale handle must not drop the new claim.
        release(a);
        assert!(owns(b), "stale release dropped another job's claim");
        release(b);
        assert!(!owns(b));
    }

    /// #2872: the check and the signal are one critical section. A release
    /// racing the signal waits until it is out, so the signal never lands
    /// on a number that was given up after the check.
    #[test]
    fn a_release_cannot_slip_between_the_check_and_the_signal() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        let held = claim(N + 2);
        let released = Arc::new(AtomicBool::new(false));
        let waiter = {
            let released = Arc::clone(&released);
            move || {
                release(held);
                released.store(true, Ordering::SeqCst);
            }
        };
        let seen_mid_signal = while_owned(held, |_| {
            let t = std::thread::spawn(waiter);
            // Ample time for an unlocked release to finish.
            std::thread::sleep(Duration::from_millis(150));
            (released.load(Ordering::SeqCst), t)
        });
        let (released_mid_signal, t) = seen_mid_signal.expect("claim was live");
        t.join().expect("release thread");
        assert!(!released_mid_signal, "release interleaved with the signal");
        assert!(released.load(Ordering::SeqCst));
        assert!(!owns(held), "the queued release still applied");
    }

    #[test]
    fn a_claim_is_removed_only_when_the_result_says_gone() {
        let held = claim(N + 3);
        assert_eq!(while_owned_unless_gone(held, |p| p, |_| false), Some(N + 3));
        assert!(owns(held), "a result that is not `gone` cost the claim");

        let seen = while_owned_unless_gone(held, |p| p, |p| *p == N + 3);
        assert_eq!(seen, Some(N + 3), "the result is still returned");
        assert!(!owns(held), "a `gone` result kept the claim");
    }

    #[test]
    fn a_stale_handle_cannot_give_up_the_new_claim() {
        let stale = claim(N + 4);
        let current = claim(N + 4);
        assert_eq!(while_owned_unless_gone(stale, |p| p, |_| true), None);
        assert!(owns(current), "a stale handle dropped another job's claim");
        release(current);
    }

    #[test]
    fn an_unowned_handle_is_never_let_through() {
        assert_eq!(while_owned(OwnedPid::unowned(N + 1), |_| ()), None);
        assert_eq!(while_owned(OwnedPid::unowned(0), |_| ()), None);
    }
}
