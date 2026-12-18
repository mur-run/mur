//! Give up a child's pid claim before the child is reaped (#2877).
//!
//! [`super::owned`] lets a signal through only while the claim is live, and
//! holds the table locked until the signal is out. That is only as good as
//! the claim's lifetime: if the child were reaped first and released after,
//! the number could be handed to a stranger in between while the claim still
//! said "ours", and a racing cancel would `killpg` the stranger's group.
//!
//! So on Unix the waiter observes the exit without reaping
//! (`waitid(…, WEXITED | WNOWAIT)`), releases the claim, and only then reaps
//! through tokio. Until the reap the zombie keeps the number, so it cannot be
//! reused while any claim on it exists. That works on Linux and macOS alike;
//! `pidfd_send_signal` would be Linux-only.
//!
//! The observation is async: it wakes on `SIGCHLD` rather than parking a
//! blocking thread on `waitid`, so a dropped waiter (quit, runtime shutdown)
//! leaves nothing behind. tokio does not reap a child it holds until its
//! `wait` is polled, which happens only after the release.
//!
//! On Windows the order stays reap-then-release: the waiter still holds the
//! child's process handle when it releases, and an open handle keeps the
//! number from being reused.

use std::process::ExitStatus;

use super::owned::{self, OwnedPid};

/// Wait for `child` to exit, give up `owned`, and reap the child — in the
/// order that leaves no moment where the number is free while still claimed.
pub(super) async fn wait_and_release(
    child: &mut tokio::process::Child,
    owned: OwnedPid,
) -> std::io::Result<ExitStatus> {
    wait_and_release_with(child, owned, |_| ()).await
}

/// [`wait_and_release`] with a hook run just before the release, so a test
/// can stand in the window and check the child is not reaped yet.
pub(super) async fn wait_and_release_with(
    child: &mut tokio::process::Child,
    owned: OwnedPid,
    before_release: impl FnOnce(u32),
) -> std::io::Result<ExitStatus> {
    #[cfg(unix)]
    {
        if let Some(pid) = child.id() {
            // An error here (ECHILD: something else already reaped it, or no
            // SIGCHLD stream) cannot be fixed by waiting longer; fall through
            // to the release and let tokio's `wait` report the outcome.
            if let Err(e) = exited_unreaped(pid).await {
                tracing::debug!(pid, error = %e, "shell: could not observe exit without reaping");
            }
        }
        before_release(owned.pid());
        owned::release(owned);
        child.wait().await
    }
    #[cfg(not(unix))]
    {
        let status = child.wait().await;
        before_release(owned.pid());
        owned::release(owned);
        status
    }
}

/// Resolve once `pid` (our own child) has terminated, leaving it a zombie.
#[cfg(unix)]
async fn exited_unreaped(pid: u32) -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    // Subscribe before the first check: an exit between the check and the
    // subscription would otherwise never wake us.
    let mut sigchld = signal(SignalKind::child())?;
    loop {
        if has_exited(pid)? {
            return Ok(());
        }
        // `SIGCHLD` is coalesced and shared with every other child, so a
        // wake-up only means "check again".
        if sigchld.recv().await.is_none() {
            return Err(std::io::Error::other("SIGCHLD stream closed"));
        }
    }
}

/// Has `pid` terminated? Never reaps it (`WNOWAIT`) and never blocks.
#[cfg(unix)]
pub(super) fn has_exited(pid: u32) -> std::io::Result<bool> {
    loop {
        // SAFETY: `siginfo_t` is plain data and all-zero is a valid value;
        // `waitid` only writes into it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: a query on our own child with a valid out-pointer. WNOWAIT
        // leaves the child waitable, so tokio's later `wait` still reaps it.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            // With WNOHANG, "nothing to report" is rc 0 and a zero `si_pid`.
            // SAFETY: `waitid` filled `info` for a child-state change, or
            // left it zeroed; `si_pid` is valid for both.
            return Ok(unsafe { info.si_pid() } != 0);
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

#[cfg(all(test, unix))]
#[path = "reap_tests.rs"]
mod tests;
