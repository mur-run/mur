//! Watching for a child's exit without reaping it, and how often to retry.
//!
//! Nothing here touches the claim: [`super::Waiter`] decides what an
//! observation means for it (see the parent module's docs).

use std::time::Duration;

/// `ECHILD`: the child is no longer ours to wait for.
pub(super) fn is_echild(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(libc::ECHILD)
}

/// Doubling pauses between retries, capped.
#[derive(Debug, Clone, Copy)]
pub(super) struct Pace {
    /// Pause after the first failure.
    pub(super) initial: Duration,
    /// No pause is longer than this.
    pub(super) max: Duration,
}

impl Pace {
    /// The pause after `pause`.
    pub(super) fn grow(self, pause: Duration) -> Duration {
        (pause * 2).min(self.max)
    }
}

/// How hard to retry a failed observation before giving up on it.
#[derive(Debug, Clone, Copy)]
pub(super) struct Backoff {
    /// Total observation attempts, the first included.
    pub(super) attempts: usize,
    /// Pauses between attempts, and later between `try_wait` retries.
    pub(super) pace: Pace,
}

/// Eight attempts, so seven pauses: 20, 40, 80, 160, 320, 500, 500 ms
/// (1.62 s in all) — the 500 ms cap is reached.
pub(super) const OBSERVE_BACKOFF: Backoff = Backoff {
    attempts: 8,
    pace: Pace {
        initial: Duration::from_millis(20),
        max: Duration::from_millis(500),
    },
};

/// How often [`super::Waiter::linger`] retries the reap and the kill: 1 s doubling
/// to 30 s. Unbounded in count; the group may resist for a long time.
pub(super) const LINGER_PACE: Pace = Pace {
    initial: Duration::from_secs(1),
    max: Duration::from_secs(30),
};

/// How often to look when `SIGCHLD` cannot be awaited. The count is not
/// bounded (the child may run for hours), the pause is: 10 ms doubling to
/// 200 ms.
const POLL_PACE: Pace = Pace {
    initial: Duration::from_millis(10),
    max: Duration::from_millis(200),
};

/// What the observation concluded about the child.
pub(super) enum Observed {
    /// Terminated and not yet reaped.
    Exited,
    /// `ECHILD`: not our child any more; nothing left to protect.
    NotOurs,
    /// Every attempt failed; the child's state is unknown.
    Unknown,
}

/// Observe `pid`'s exit, retrying failures with doubling pauses.
pub(super) async fn observe_exit<F, Fut>(pid: u32, observe: &mut F, backoff: Backoff) -> Observed
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = std::io::Result<()>>,
{
    let mut pause = backoff.pace.initial;
    for attempt in 1..=backoff.attempts {
        match observe(pid).await {
            Ok(()) => return Observed::Exited,
            Err(e) if is_echild(&e) => return Observed::NotOurs,
            Err(e) => {
                tracing::debug!(pid, attempt, error = %e, "shell: could not observe exit without reaping");
                if attempt < backoff.attempts {
                    tokio::time::sleep(pause).await;
                    pause = backoff.pace.grow(pause);
                }
            }
        }
    }
    Observed::Unknown
}

/// Resolve once `pid` (our own child) has terminated, leaving it a zombie.
///
/// Wakes on `SIGCHLD`; if that cannot be subscribed to, or its stream ends,
/// it polls [`has_exited`] on [`POLL_PACE`] instead. Only a failing `waitid`
/// is an error.
pub(super) async fn exited_unreaped(pid: u32) -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    // Subscribe before the first check: an exit between the check and the
    // subscription would otherwise never wake us.
    let sigchld = match signal(SignalKind::child()) {
        Ok(s) => Some(s),
        Err(e) => {
            tracing::debug!(pid, error = %e, "shell: no SIGCHLD listener; polling for the exit");
            None
        }
    };
    exited_unreaped_via(pid, sigchld, POLL_PACE).await
}

/// [`exited_unreaped`] with the signal stream injectable (`None`: poll).
pub(super) async fn exited_unreaped_via(
    pid: u32,
    mut sigchld: Option<tokio::signal::unix::Signal>,
    poll: Pace,
) -> std::io::Result<()> {
    let mut pause = poll.initial;
    loop {
        if has_exited(pid)? {
            return Ok(());
        }
        // `SIGCHLD` is coalesced and shared with every other child, so a
        // wake-up only means "check again".
        if let Some(s) = sigchld.as_mut() {
            if s.recv().await.is_some() {
                continue;
            }
            // The stream ended: fall back to polling.
            sigchld = None;
        }
        tokio::time::sleep(pause).await;
        pause = poll.grow(pause);
    }
}

/// Has `pid` terminated? Never reaps it (`WNOWAIT`) and never blocks.
pub(in super::super) fn has_exited(pid: u32) -> std::io::Result<bool> {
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
