//! Disposing of a child that was spawned but found no shell or job slot
//! (#2870).
//!
//! Split from `run.rs`, which drives a child that *did* get a slot; this is
//! the same ending (kill, reap, release) for one that did not.

use std::future::Future;
use std::io;
use std::process::ExitStatus;
use std::time::Duration;

use super::owned::{self, OwnedPid};
use super::reap::Waiter;
use super::run::{SIGKILL_NUM, signal_group};

/// How long [`refuse_child`] waits in the foreground for a killed child to be
/// reaped before handing the rest of the wait to a background task.
pub const REFUSE_REAP_GRACE: Duration = Duration::from_secs(2);
/// First pause before retrying a `wait` that failed (other than `ECHILD`).
pub const REFUSE_RETRY_START: Duration = Duration::from_millis(250);
/// Ceiling for the doubling retry pause, so a stuck reap costs one quiet
/// wake-up per this interval and no more.
pub const REFUSE_RETRY_MAX: Duration = Duration::from_secs(30);

/// The clocks [`dispose`] runs on; tests shrink them.
#[derive(Debug, Clone, Copy)]
struct Timing {
    grace: Duration,
    retry_start: Duration,
    retry_max: Duration,
}

const TIMING: Timing = Timing {
    grace: REFUSE_REAP_GRACE,
    retry_start: REFUSE_RETRY_START,
    retry_max: REFUSE_RETRY_MAX,
};

/// The three things [`dispose`] needs from a child. A seam so the error
/// paths, which a real process cannot be made to hit on demand, are tested.
trait Reap: Send + 'static {
    /// Non-blocking reap: `Ok(Some)` means reaped by this very call.
    fn try_reap(&mut self) -> io::Result<Option<ExitStatus>>;
    /// Kill the direct child (not its group).
    fn kill(&mut self) -> io::Result<()>;
    /// Wait for and reap the child.
    fn reap(&mut self) -> impl Future<Output = io::Result<ExitStatus>> + Send;
}

impl Reap for tokio::process::Child {
    fn try_reap(&mut self) -> io::Result<Option<ExitStatus>> {
        self.try_wait()
    }
    fn kill(&mut self) -> io::Result<()> {
        self.start_kill()
    }
    fn reap(&mut self) -> impl Future<Output = io::Result<ExitStatus>> + Send {
        self.wait()
    }
}

/// A `Waiter` is reaped through its `Child`. It still owns the claim, so a
/// refusal task that is dropped (runtime shutdown) releases it before the
/// `Child` goes, unless its group could not be killed; the explicit release in [`dispose`] stays the normal path and
/// a second release is a no-op.
impl Reap for Waiter {
    fn try_reap(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child_mut().try_wait()
    }
    fn kill(&mut self) -> io::Result<()> {
        self.child_mut().start_kill()
    }
    fn reap(&mut self) -> impl Future<Output = io::Result<ExitStatus>> + Send {
        self.child_mut().wait()
    }
}

/// Dispose of a child that was spawned but found no shell or job slot (#2870).
///
/// Killing the group is not enough: the child must also be reaped, or it
/// lingers as a zombie, and its claim must be released, or the number stays
/// "owned" after the OS recycles it for an unrelated process — which murmur
/// would then be willing to signal (#2851).
///
/// The caller is never held longer than [`REFUSE_REAP_GRACE`]; whatever is
/// left continues in a background task that owns the `Child`. The claim is
/// released only when the child itself is accounted for, never on a clock:
///
/// - reaped by `try_wait` or `wait` — released at once. Release-after-reap
///   is safe here, unlike in `run` (#2877): a refused child never reached a
///   slot or the job table, so no cancel holds its handle to race the gap;
/// - `wait` reports `ECHILD` (unix only) — reaped elsewhere, so the number is
///   no longer ours to hold;
/// - `wait` fails any other way — the `wait` is retried on the same `Child`
///   with a doubling pause capped at [`REFUSE_RETRY_MAX`], and the claim is
///   held until one of the two cases above. A pid-liveness probe is
///   deliberately not used: it cannot tell our child from a stranger that
///   reused the number, and a zombie still answers it.
///
/// If `wait` never succeeds, the claim can be released only when the
/// background task itself is dropped (for example at runtime shutdown):
/// dropping the task drops the `Waiter`, and `Waiter::drop` kills the group
/// and releases the claim, or keeps it if that kill is denied. Until
/// then the claim's table entry, the task and the `Child` it owns live on,
/// at the cost of one wake-up per [`REFUSE_RETRY_MAX`]; an
/// error is logged once, when the pause first reaches that ceiling. Holding
/// is the safe side because a number cannot be recycled while its child is
/// unreaped, so as long as the failing `wait` means "not reaped yet" the
/// claim still names our child. Releasing on a failure would drop that
/// guarantee blind. The residual risk, accepted: a child reaped elsewhere
/// without `wait` ever reporting `ECHILD` leaves the claim on a number the
/// OS may hand to a stranger. Off unix there is no `ECHILD`, so every `wait`
/// failure takes the retry path.
pub async fn refuse_child(waiter: Waiter) {
    let owned = waiter.claim();
    signal_group(owned, SIGKILL_NUM);
    dispose(waiter, owned, TIMING).await;
}

async fn dispose<C: Reap>(mut child: C, owned: OwnedPid, t: Timing) {
    // Fallback for the direct child: `killpg` reports success when it reaches
    // ANY member and fails outright on EPERM, so the group kill alone does not
    // prove the shell itself got it. The child is not yet reaped, so its pid
    // is still ours and this cannot hit a stranger. Skipped once the child has
    // exited: on Windows, terminating an exited process is an error.
    match child.try_reap() {
        // Reaped by `try_wait` itself: release now; nothing else holds this
        // handle, so the reap-to-release gap has no one to race it (#2877).
        Ok(Some(_)) => {
            owned::release(owned);
            return;
        }
        Ok(None) => {
            if let Err(e) = child.kill() {
                tracing::warn!(pid = owned.pid(), error = %e, "refused child: direct kill failed");
            }
        }
        // Fall through to `wait`, which classifies the failure.
        Err(_) => {}
    }
    match tokio::time::timeout(t.grace, child.reap()).await {
        Ok(r) => {
            if let Some(e) = settle(r, owned) {
                tracing::warn!(
                    pid = owned.pid(),
                    error = %e,
                    "refused child: wait failed; holding the claim and retrying the wait"
                );
                tokio::spawn(keep_reaping(child, owned, t, t.retry_start));
            }
        }
        Err(_) => {
            tracing::warn!(
                pid = owned.pid(),
                grace = ?t.grace,
                "refused child not reaped within the grace; waiting in the background"
            );
            tokio::spawn(keep_reaping(child, owned, t, Duration::ZERO));
        }
    }
}

/// Release `owned` if `r` accounts for the child; otherwise hand back the
/// error and keep the claim.
fn settle(r: io::Result<ExitStatus>, owned: OwnedPid) -> Option<io::Error> {
    match r {
        Ok(_) => {}
        Err(e) if already_reaped(&e) => {
            tracing::debug!(
                pid = owned.pid(),
                "refused child: already reaped elsewhere (ECHILD)"
            );
        }
        Err(e) => return Some(e),
    }
    owned::release(owned);
    None
}

/// Wait on the same `Child` until it is accounted for, pausing `first` and
/// then a doubling interval between failed attempts. Never releases on a
/// failure.
async fn keep_reaping<C: Reap>(mut child: C, owned: OwnedPid, t: Timing, first: Duration) {
    let mut pause = first;
    let mut reported = false;
    loop {
        if !pause.is_zero() {
            tokio::time::sleep(pause).await;
        }
        let Some(e) = settle(child.reap().await, owned) else {
            return;
        };
        pause = (pause * 2).clamp(t.retry_start, t.retry_max);
        if pause == t.retry_max && !reported {
            reported = true;
            tracing::error!(
                pid = owned.pid(),
                error = %e,
                retry = ?t.retry_max,
                "refused child still cannot be reaped; holding its claim and retrying"
            );
        } else {
            tracing::debug!(pid = owned.pid(), error = %e, "refused child: wait retry failed");
        }
    }
}

/// `ECHILD`: the child was reaped by someone else (e.g. SIGCHLD ignored).
#[cfg(unix)]
fn already_reaped(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::ECHILD)
}

/// No `ECHILD` off unix; every failure is retried.
#[cfg(not(unix))]
fn already_reaped(_e: &io::Error) -> bool {
    false
}

#[cfg(test)]
mod tests;
