//! Give up a child's pid claim before the child is reaped (#2877).
//!
//! [`super::owned`] lets a signal through only while the claim is live, and
//! holds the table locked until the signal is out. That is only as good as
//! the claim's lifetime: if the child were reaped first and released after,
//! the number could be handed to a stranger in between while the claim still
//! said "ours", and a racing cancel would `killpg` the stranger's group.
//!
//! A [`Waiter`] owns both the `Child` and its claim. On Unix it guarantees:
//!
//! - **Exit observed** (`waitid(…, WEXITED | WNOWAIT)` reports it): the claim
//!   is released, then the child is reaped through tokio. The unreaped zombie
//!   keeps the number until then, so it cannot be reused while a claim on it
//!   exists. This works on Linux and macOS alike; `pidfd_send_signal` would
//!   be Linux-only. It relies on nothing else reaping the child in between:
//!   only the `Waiter` holds the `Child`, and tokio reaps a `Child` it owns
//!   only from `wait`/`try_wait` — or from its orphan reaper once the `Child`
//!   is dropped, which `Drop` (below) orders after the release.
//! - **`ECHILD`**: something else already reaped it, so the number is no
//!   longer ours to protect. The claim is released, then tokio's `wait`
//!   reports the outcome.
//! - **Any other failure to observe** says nothing about the child, which may
//!   be alive and must stay killable, so the claim is kept:
//!   - a `SIGCHLD` listener that cannot be created, or whose stream ends,
//!     only degrades the observation to polling [`has_exited`] — still
//!     non-blocking, still no reap, still release-before-reap;
//!   - if `waitid` itself keeps failing (bounded retries, see
//!     [`OBSERVE_BACKOFF`]), the waiter reaps with `try_wait` *inside* the
//!     ownership lock ([`owned::reap_and_release`]). A cancel then either
//!     sees a live claim on a child that is not reaped yet, or no claim; the
//!     lock is never held across an `.await`. A `try_wait` error other than
//!     `ECHILD` leaves the claim in place and is retried, because the child's
//!     state is unconfirmed. The retries are bounded too: once they run out
//!     the group is killed *while the claim is still held*, and only then is
//!     the claim released and the wait failed, so the job still ends (#3007).
//!     If that kill is denied, the wait still fails but the claim is kept,
//!     and a detached [`Waiter::linger`] keeps retrying the reap and the kill
//!     until one is confirmed; only then is the claim released.
//!     There is no other reap path in this module.
//! - **A dropped `Waiter`** (abort, runtime shutdown, a task dropped before
//!   its first poll) first `SIGKILL`s the child's whole group while the
//!   claim still guards it (`kill_on_drop` reaches only the leader, and no
//!   one else can signal the group once the claim is gone), then releases
//!   the claim, then drops the `Child`. A child still not reaped keeps its
//!   number, so the signal cannot reach a stranger.
//!
//! The ownership is end to end: [`super::spawn`] and [`super::spawn_argv`]
//! build the `Waiter` and return it, and `run` (or
//! [`super::refuse_child`]) takes it by value, so a `Child` and its claim are
//! never held apart. A caller's task, `run`'s own future, or the waiter task,
//! dropped before its first poll drops the `Waiter` it captured, and `Drop`
//! releases the claim. The one assumption is that the `Waiter` is the child's
//! only reaper (nothing calls `waitpid(-1)` or sets `SIGCHLD` to ignore);
//! `ECHILD` is the backstop when that does not hold.
//!
//! The observation is async: it wakes on `SIGCHLD` rather than parking a
//! blocking thread on `waitid`, so a dropped waiter leaves nothing behind.
//!
//! On Windows the order is reap-then-release, and nothing here guarantees the
//! number is still held at the release: tokio replaces its inner child with
//! the cached exit status once `wait` completes (`FusedChild::Done` in
//! tokio's `process/mod.rs`, 1.52), so the process handle may already be
//! closed. That window is accepted, not closed.

use std::process::ExitStatus;
#[cfg(unix)]
use std::time::Duration;

use super::owned::{self, OwnedPid};

/// A spawned child together with the claim on its pid.
///
/// Built by [`super::spawn`] / [`super::spawn_argv`] and consumed by
/// `run` or [`super::refuse_child`]. Move the whole value into the
/// task that drives it: dropping it, whether or not anything ever polled,
/// releases the claim first and only then drops the `Child`.
pub struct Waiter {
    claim: OwnedPid,
    released: bool,
    /// Test seam: runs after the release, immediately before `child` drops.
    #[cfg(all(test, unix))]
    _before_child_drop: DropHook,
    /// Test seam: every group signal `Drop` attempts, per waiter (a global
    /// counter would race other tests). Recorded before `signal_group`'s own
    /// ownership check, so an unconditional signal is still seen.
    #[cfg(all(test, unix))]
    drop_signals: Option<std::sync::Arc<std::sync::Mutex<Vec<i32>>>>,
    // Last on purpose: fields drop in declaration order, after `Drop::drop`.
    child: tokio::process::Child,
}

/// Runs a closure when dropped. Test-only.
#[cfg(all(test, unix))]
#[derive(Default)]
struct DropHook(Option<Box<dyn FnOnce() + Send>>);

#[cfg(all(test, unix))]
impl Drop for DropHook {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

impl Waiter {
    /// Take over `child` and its claim. Synchronous on purpose: the task that
    /// waits receives one value owning both.
    pub(super) fn new(child: tokio::process::Child, claim: OwnedPid) -> Self {
        Self {
            claim,
            released: false,
            #[cfg(all(test, unix))]
            _before_child_drop: DropHook::default(),
            #[cfg(all(test, unix))]
            drop_signals: None,
            child,
        }
    }

    /// The claim on this child's pid. `Copy`, so a caller keeps it for the
    /// slot and the job table while the `Waiter` itself moves into a task.
    pub fn claim(&self) -> OwnedPid {
        self.claim
    }

    /// Take the child's piped stdout, if still there.
    pub(super) fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.stdout.take()
    }

    /// Take the child's piped stderr, if still there.
    pub(super) fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.stderr.take()
    }

    /// The `Child`, for [`super::refuse`] (which reaps without `wait`'s
    /// observation) and for tests. It must not be used to reap and then skip
    /// the claim's release; `Drop` still covers that.
    pub(super) fn child_mut(&mut self) -> &mut tokio::process::Child {
        &mut self.child
    }

    /// Run `f` when the `Child` is about to drop, after the claim's release.
    #[cfg(all(test, unix))]
    pub(super) fn on_child_drop(&mut self, f: impl FnOnce() + Send + 'static) {
        self._before_child_drop = DropHook(Some(Box::new(f)));
    }

    /// Record every group signal `Drop` attempts for this waiter.
    #[cfg(all(test, unix))]
    pub(super) fn observe_drop_signals(&mut self) -> std::sync::Arc<std::sync::Mutex<Vec<i32>>> {
        let seen = std::sync::Arc::default();
        self.drop_signals = Some(std::sync::Arc::clone(&seen));
        seen
    }

    /// Give up the claim, once.
    fn release(&mut self) {
        if !self.released {
            self.released = true;
            owned::release(self.claim);
        }
    }

    /// Wait for the child to exit, give up the claim, and reap the child — in
    /// the order the module docs describe.
    #[cfg(unix)]
    pub async fn wait(self) -> std::io::Result<ExitStatus> {
        self.wait_with(exited_unreaped, OBSERVE_BACKOFF, |_| ())
            .await
    }

    /// Windows: reap, then release. The module docs say why the process
    /// handle is not relied on to hold the number across the release.
    #[cfg(not(unix))]
    pub async fn wait(mut self) -> std::io::Result<ExitStatus> {
        let status = self.child.wait().await;
        self.release();
        status
    }

    /// [`Waiter::wait`] with the observation and its backoff injectable, and
    /// a hook run in the window after the release and just before the reap,
    /// so a test can stand there and check the child is not reaped yet.
    #[cfg(unix)]
    async fn wait_with<F, Fut>(
        mut self,
        mut observe: F,
        backoff: Backoff,
        before_reap: impl FnOnce(u32),
    ) -> std::io::Result<ExitStatus>
    where
        F: FnMut(u32) -> Fut,
        Fut: Future<Output = std::io::Result<()>>,
    {
        let observed = match self.child.id() {
            Some(pid) => observe_exit(pid, &mut observe, backoff).await,
            // Already reaped: nothing to observe, nothing to protect.
            None => Observed::NotOurs,
        };
        match observed {
            Observed::Exited | Observed::NotOurs => {
                self.release();
                before_reap(self.claim.pid());
                self.child.wait().await
            }
            Observed::Unknown => {
                let result = self
                    .reap_unconfirmed(backoff, |c| c.try_wait(), kill_group)
                    .await;
                // Still claimed: the group could not be killed. The job ends
                // now; the claim stays until the reap or the kill is
                // confirmed, in the background.
                if !self.released {
                    tokio::spawn(self.linger(LINGER_PACE, |c| c.try_wait(), kill_group));
                }
                result
            }
        }
    }

    /// The child's state could not be observed, so the claim stays until a
    /// reap is confirmed. The reap and the removal of the claim happen in one
    /// critical section; the pause between attempts happens outside it.
    ///
    /// A `try_wait` error other than `ECHILD` keeps the claim and is retried,
    /// at most `backoff.attempts` times in all. If it is still failing then,
    /// the group is killed while the claim is still held — the child may be
    /// alive, and a held claim means its number cannot have been reused — and
    /// only after that is the claim released and an error returned, so the
    /// job gets its `ShellDone` instead of waiting forever (#3007). The kill
    /// leaves the child a zombie nobody reaped, which keeps its number taken
    /// until tokio's orphan reaper collects it after the `Child` drops.
    ///
    /// The failures counted are consecutive: an `Ok(None)` (confirmed still
    /// running) resets the count, so scattered failures over a long run never
    /// add up to a kill.
    ///
    /// If the kill itself fails (`killpg` denied for every member), the claim
    /// is **kept** — the group may still be running — and the error says so.
    /// `released` stays `false`, and the caller hands the `Waiter` to
    /// [`Waiter::linger`].
    ///
    /// `try_wait` and `kill` are injectable so a test can make them fail.
    #[cfg(unix)]
    async fn reap_unconfirmed(
        &mut self,
        backoff: Backoff,
        mut try_wait: impl FnMut(&mut tokio::process::Child) -> std::io::Result<Option<ExitStatus>>,
        kill: impl FnOnce(OwnedPid) -> bool,
    ) -> std::io::Result<ExitStatus> {
        let pace = backoff.pace;
        tracing::warn!(
            pid = self.claim.pid(),
            "shell: exit could not be observed; reaping under the ownership lock"
        );
        let claim = self.claim;
        let mut pause = pace.initial;
        let mut failures = 0usize;
        loop {
            let reaped = owned::reap_and_release(
                claim,
                || try_wait(&mut self.child),
                |e| e.raw_os_error() == Some(libc::ECHILD),
            );
            match reaped {
                // Either way the claim left the table inside the lock.
                Ok(Some(status)) => {
                    self.released = true;
                    return Ok(status);
                }
                Err(e) if e.raw_os_error() == Some(libc::ECHILD) => {
                    self.released = true;
                    return Err(e);
                }
                // Confirmed running: only consecutive failures count.
                Ok(None) => failures = 0,
                // Unconfirmed: the child may be alive, so the claim stays.
                Err(e) => {
                    failures += 1;
                    if failures >= backoff.attempts {
                        return Err(self.give_up_unconfirmed(failures, e, kill));
                    }
                    tracing::debug!(pid = claim.pid(), error = %e, "shell: try_wait failed; retrying");
                }
            }
            tokio::time::sleep(pause).await;
            pause = pace.grow(pause);
        }
    }

    /// The end of [`Waiter::reap_unconfirmed`]'s retries: kill the group under
    /// the still-held claim, release it only if the kill went through, and
    /// say why the wait failed.
    #[cfg(unix)]
    fn give_up_unconfirmed(
        &mut self,
        failures: usize,
        last: std::io::Error,
        kill: impl FnOnce(OwnedPid) -> bool,
    ) -> std::io::Error {
        let pid = self.claim.pid();
        if kill(self.claim) {
            tracing::warn!(
                pid,
                failures,
                error = %last,
                "shell: try_wait keeps failing; killed the group under its claim and gave up the wait"
            );
            // After the kill, never before: the claim is what kept the number ours.
            self.release();
            return std::io::Error::other(format!(
                "exit not confirmed after {failures} failed reaps; process group killed: {last}"
            ));
        }
        tracing::warn!(
            pid,
            failures,
            error = %last,
            "shell: try_wait keeps failing and the group could not be killed; keeping the claim"
        );
        std::io::Error::other(format!(
            "exit not confirmed after {failures} failed reaps; process group could not be \
             killed and may still be running (pid {pid} stays claimed): {last}"
        ))
    }

    /// After [`Waiter::reap_unconfirmed`] gave up without a kill: keep trying,
    /// on a slow pace, until the reap is confirmed (`Ok(Some)` or `ECHILD`,
    /// the claim leaving the table under the lock as before) or the group is
    /// killed under the still-held claim — then release. No path here
    /// releases the claim on anything less (#3007).
    ///
    /// Runs detached; a runtime shutdown that drops it hands over to `Drop`,
    /// which tries the group kill once more and releases, as for any other
    /// dropped `Waiter`.
    #[cfg(unix)]
    async fn linger(
        mut self,
        pace: Pace,
        mut try_wait: impl FnMut(&mut tokio::process::Child) -> std::io::Result<Option<ExitStatus>>,
        mut kill: impl FnMut(OwnedPid) -> bool,
    ) {
        let claim = self.claim;
        let mut pause = pace.initial;
        loop {
            tokio::time::sleep(pause).await;
            pause = pace.grow(pause);
            let reaped = owned::reap_and_release(
                claim,
                || try_wait(&mut self.child),
                |e| e.raw_os_error() == Some(libc::ECHILD),
            );
            match reaped {
                Ok(Some(_)) => {
                    self.released = true;
                    return;
                }
                Err(e) if e.raw_os_error() == Some(libc::ECHILD) => {
                    self.released = true;
                    return;
                }
                // Not reaped: the claim is still ours, so a kill is safe.
                Ok(None) | Err(_) => {
                    if kill(claim) {
                        tracing::info!(
                            pid = claim.pid(),
                            "shell: lingering group killed; claim released"
                        );
                        self.release();
                        return;
                    }
                }
            }
        }
    }
}

/// The real group kill, `SIGKILL` under the claim.
#[cfg(unix)]
fn kill_group(claim: OwnedPid) -> bool {
    super::run::signal_group(claim, super::run::SIGKILL_NUM)
}

impl Drop for Waiter {
    fn drop(&mut self) {
        // A child dropped before its exit was handled (abort, shutdown, a
        // task never polled) is only killed by `kill_on_drop`, and that
        // reaches the leader alone. Once the claim is gone `ShellState`'s
        // backstop can no longer reach the group either, so kill it here,
        // while the claim is still live. `id()` is `None` once tokio reaped
        // the child, and a reaped number is never signalled.
        #[cfg(unix)]
        if !self.released && self.child.id().is_some() {
            #[cfg(test)]
            if let Some(Ok(mut seen)) = self.drop_signals.as_ref().map(|s| s.lock()) {
                seen.push(super::run::SIGKILL_NUM);
            }
            super::run::signal_group(self.claim, super::run::SIGKILL_NUM);
        }
        // Before the `Child` field drops: tokio may kill and reap it then.
        self.release();
    }
}

/// Doubling pauses between retries, capped.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
struct Pace {
    /// Pause after the first failure.
    initial: Duration,
    /// No pause is longer than this.
    max: Duration,
}

#[cfg(unix)]
impl Pace {
    /// The pause after `pause`.
    fn grow(self, pause: Duration) -> Duration {
        (pause * 2).min(self.max)
    }
}

/// How hard to retry a failed observation before giving up on it.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
struct Backoff {
    /// Total observation attempts, the first included.
    attempts: usize,
    /// Pauses between attempts, and later between `try_wait` retries.
    pace: Pace,
}

/// Eight attempts, so seven pauses: 20, 40, 80, 160, 320, 500, 500 ms
/// (1.62 s in all) — the 500 ms cap is reached.
#[cfg(unix)]
const OBSERVE_BACKOFF: Backoff = Backoff {
    attempts: 8,
    pace: Pace {
        initial: Duration::from_millis(20),
        max: Duration::from_millis(500),
    },
};

/// How often [`Waiter::linger`] retries the reap and the kill: 1 s doubling
/// to 30 s. Unbounded in count; the group may resist for a long time.
#[cfg(unix)]
const LINGER_PACE: Pace = Pace {
    initial: Duration::from_secs(1),
    max: Duration::from_secs(30),
};

/// How often to look when `SIGCHLD` cannot be awaited. The count is not
/// bounded (the child may run for hours), the pause is: 10 ms doubling to
/// 200 ms.
#[cfg(unix)]
const POLL_PACE: Pace = Pace {
    initial: Duration::from_millis(10),
    max: Duration::from_millis(200),
};

/// What the observation concluded about the child.
#[cfg(unix)]
enum Observed {
    /// Terminated and not yet reaped.
    Exited,
    /// `ECHILD`: not our child any more; nothing left to protect.
    NotOurs,
    /// Every attempt failed; the child's state is unknown.
    Unknown,
}

/// Observe `pid`'s exit, retrying failures with doubling pauses.
#[cfg(unix)]
async fn observe_exit<F, Fut>(pid: u32, observe: &mut F, backoff: Backoff) -> Observed
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = std::io::Result<()>>,
{
    let mut pause = backoff.pace.initial;
    for attempt in 1..=backoff.attempts {
        match observe(pid).await {
            Ok(()) => return Observed::Exited,
            Err(e) if e.raw_os_error() == Some(libc::ECHILD) => return Observed::NotOurs,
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
#[cfg(unix)]
async fn exited_unreaped(pid: u32) -> std::io::Result<()> {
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
#[cfg(unix)]
async fn exited_unreaped_via(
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
