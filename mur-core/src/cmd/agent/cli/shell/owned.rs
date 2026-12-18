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
//! signal is delivered only through [`while_owned`], which compares the token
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
//! stranger yet still reads as ours. So the release always happens while the
//! number is still held — on Unix by the unreaped zombie (the waiter observes
//! the exit with `WNOWAIT`, releases, then reaps; see `super::reap`, #2877),
//! on Windows by the child's open process handle. So no handle a cancel can
//! hold is ever still claimed on a number the OS could have reused. (A child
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
/// (its owner's release cannot have been skipped, but a test may) is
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

/// Whether `owned` is still a live claim: spawned by us and not yet released.
pub(super) fn owns(owned: OwnedPid) -> bool {
    table().get(&owned.pid) == Some(&owned.token)
}

/// Run `f` on the pid only while `owned` is still a live claim, holding the
/// table locked until `f` returns so no release can interleave. `None` when
/// the claim is gone. `f` must not call back into this module.
pub(super) fn while_owned<R>(owned: OwnedPid, f: impl FnOnce(u32) -> R) -> Option<R> {
    let t = table();
    (owned.token != NO_TOKEN && t.get(&owned.pid) == Some(&owned.token)).then(|| f(owned.pid))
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
    fn an_unowned_handle_is_never_let_through() {
        assert_eq!(while_owned(OwnedPid::unowned(N + 1), |_| ()), None);
        assert_eq!(while_owned(OwnedPid::unowned(0), |_| ()), None);
    }
}
