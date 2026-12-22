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
//!     state is unconfirmed. The retries are bounded too: after enough
//!     failures in a row the group is killed *while the claim is still
//!     held*, and only then is the claim released and the wait failed, so
//!     the job still ends (#3007).
//!     If that kill is denied, the wait still fails but the claim is kept,
//!     and a detached [`Waiter::linger`] keeps retrying the reap and the kill
//!     until one is confirmed; only then is the claim released.
//!     There is no other reap path in this module.
//! - **A dropped `Waiter`** (abort, runtime shutdown, a task dropped before
//!   its first poll) first `SIGKILL`s the child's whole group while the
//!   claim still guards it (no one else can signal the group once the claim
//!   is gone), then releases the claim, then drops the `Child`. A child still
//!   not reaped keeps its number, so the signal cannot reach a stranger.
//!   tokio's `kill_on_drop` is off on Unix, so this is the only kill. If that
//!   kill is denied (e.g. a setuid `sudo …` leader in the group) — on abort,
//!   a cancelled job, or shutdown alike — the claim is **kept**, the child's
//!   pipes are closed, and the `Child` is handed to a detached [`Waiter::linger`] that
//!   reaps it once it exits (or kills it once a kill lands) and only then
//!   releases the claim. Only when no runtime can take that task (no runtime
//!   on this thread, or a shutdown that drops the task at once — the
//!   hand-off is made once, never re-handed) is the `Child` leaked instead:
//!   nothing then reaps it, so its zombie or live process keeps the number
//!   for as long as the claim says "ours". That process is the price; the
//!   alternative is a claim that can outlive its number (#3007).
//!
//! The ownership is end to end: [`super::spawn`] and [`super::spawn_argv`]
//! build the `Waiter` and return it, and `run` (or
//! [`super::refuse_child`]) takes it by value, so a `Child` and its claim are
//! never held apart. A caller's task, `run`'s own future, or the waiter task,
//! dropped before its first poll drops the `Waiter` it captured, and `Drop`
//! settles the claim as described above. The one assumption is that the
//! `Waiter` is the child's only reaper (nothing calls `waitpid(-1)` or sets
//! `SIGCHLD` to ignore); `ECHILD` is the backstop when that does not hold, both here and in
//! `signal_group`, which asks the kernel before every signal (#3021).
//!
//! The observation is async: it wakes on `SIGCHLD` rather than parking a
//! blocking thread on `waitid`, so a dropped waiter leaves no thread behind.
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
#[cfg(unix)]
use super::unconfirmed::{GroupKill, UnconfirmedExit};

/// A spawned child together with the claim on its pid.
///
/// Built by [`super::spawn`] / [`super::spawn_argv`] and consumed by
/// `run` or [`super::refuse_child`]. Move the whole value into the
/// task that drives it: dropping it, whether or not anything ever polled,
/// kills the group, then releases the claim, and only then drops the `Child`
/// (a denied kill keeps both; see the module docs).
pub struct Waiter {
    claim: OwnedPid,
    released: bool,
    /// Already given to a detached [`Waiter::linger`]. A `Drop` of this
    /// waiter must not hand it off again: during shutdown the new task would
    /// be dropped at once and loop back here.
    #[cfg(unix)]
    handed_off: bool,
    /// Test seam: hand-offs made by `Drop`, shared with the heir.
    #[cfg(all(test, unix))]
    hand_offs: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// Test seam: runs after the release, immediately before `child` drops.
    #[cfg(all(test, unix))]
    _before_child_drop: DropHook,
    /// Test seam: every group signal `Drop` attempts, per waiter (a global
    /// counter would race other tests). Recorded before `signal_group`'s own
    /// ownership check, so an unconditional signal is still seen.
    #[cfg(all(test, unix))]
    drop_signals: Option<std::sync::Arc<std::sync::Mutex<Vec<i32>>>>,
    /// Test seam: make `Drop`'s group kill report "denied" without sending.
    #[cfg(all(test, unix))]
    deny_drop_kill: bool,
    // Dropped by hand in `Drop::drop`, after the release — or leaked when
    // the claim has to stay (see the module docs).
    child: std::mem::ManuallyDrop<tokio::process::Child>,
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
            #[cfg(unix)]
            handed_off: false,
            #[cfg(all(test, unix))]
            hand_offs: Default::default(),
            #[cfg(all(test, unix))]
            _before_child_drop: DropHook::default(),
            #[cfg(all(test, unix))]
            drop_signals: None,
            #[cfg(all(test, unix))]
            deny_drop_kill: false,
            child: std::mem::ManuallyDrop::new(child),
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

    /// Make `Drop`'s group kill fail as if `killpg` were denied.
    #[cfg(all(test, unix))]
    pub(super) fn deny_drop_kill(&mut self) {
        self.deny_drop_kill = true;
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

    /// [`Waiter::wait_fallback`] with the real `try_wait`, kill, and linger
    /// pace.
    #[cfg(unix)]
    async fn wait_with<F, Fut>(
        self,
        observe: F,
        backoff: Backoff,
        before_reap: impl FnOnce(u32),
    ) -> std::io::Result<ExitStatus>
    where
        F: FnMut(u32) -> Fut,
        Fut: Future<Output = std::io::Result<()>>,
    {
        self.wait_fallback(
            observe,
            backoff,
            before_reap,
            |c| c.try_wait(),
            kill_group,
            LINGER_PACE,
        )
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

    /// [`Waiter::wait`] with every seam injectable: the observation and its
    /// backoff, a hook run in the window after the release and just before
    /// the reap (so a test can stand there and check the child is not reaped
    /// yet), and the fallback's `try_wait`, group kill, and linger pace, so a
    /// test can drive the whole path from `wait` into a detached
    /// [`Waiter::linger`].
    #[cfg(unix)]
    async fn wait_fallback<F, Fut, T, K>(
        mut self,
        mut observe: F,
        backoff: Backoff,
        before_reap: impl FnOnce(u32),
        mut try_wait: T,
        mut kill: K,
        linger: Pace,
    ) -> std::io::Result<ExitStatus>
    where
        F: FnMut(u32) -> Fut,
        Fut: Future<Output = std::io::Result<()>>,
        T: FnMut(&mut tokio::process::Child) -> std::io::Result<Option<ExitStatus>>
            + Send
            + 'static,
        K: FnMut(OwnedPid) -> GroupKill + Send + 'static,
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
                    .reap_unconfirmed(backoff, &mut try_wait, &mut kill)
                    .await;
                // Still claimed: the group could not be killed. The job ends
                // now; the claim stays until the reap or the kill is
                // confirmed, in the background.
                if !self.released {
                    // Set before the spawn: a task dropped unpolled still
                    // reaches `Drop` with the hand-off already spent.
                    self.handed_off = true;
                    tokio::spawn(self.linger(linger, try_wait, kill));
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
    /// up to `backoff.attempts` failures in a row. An answer of "still
    /// running" resets the count: the child is observable again, so a
    /// long-lived job is not killed for errors scattered over its life
    /// (#3027). If the run of failures reaches the bound, the group is killed
    /// while the claim is still held — the child may be alive, and a held
    /// claim means its number cannot have been reused — and
    /// only after that is the claim released and an error returned, so the
    /// job gets its `ShellDone` instead of waiting forever (#3007). The kill
    /// leaves the child a zombie nobody reaped, which keeps its number taken
    /// until tokio's orphan reaper collects it after the `Child` drops.
    ///
    /// If the kill itself fails (`killpg` denied for every member), the claim
    /// is **kept** — the group may still be running — and the error says so.
    /// `released` stays `false`, and the caller hands the `Waiter` to
    /// [`Waiter::linger`]. If the number turns out not to be ours any more, no
    /// kill is sent, the claim goes, and the error says that (#3021).
    ///
    /// `try_wait` and `kill` are injectable so a test can make them fail.
    #[cfg(unix)]
    async fn reap_unconfirmed(
        &mut self,
        backoff: Backoff,
        mut try_wait: impl FnMut(&mut tokio::process::Child) -> std::io::Result<Option<ExitStatus>>,
        kill: impl FnOnce(OwnedPid) -> GroupKill,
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
            match self.try_reap(&mut try_wait) {
                Reap::Settled(result) => return result,
                // Confirmed running: only consecutive failures count.
                Reap::Running => failures = 0,
                // Unconfirmed: the child may be alive, so the claim stays.
                Reap::Unconfirmed(e) => {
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

    /// One reap attempt under the ownership lock ([`owned::reap_and_release`]).
    /// On [`Reap::Settled`] the claim already left the table inside the lock,
    /// and `released` records that; otherwise the claim is still held.
    #[cfg(unix)]
    fn try_reap(
        &mut self,
        try_wait: &mut impl FnMut(&mut tokio::process::Child) -> std::io::Result<Option<ExitStatus>>,
    ) -> Reap {
        let child = &mut *self.child;
        match owned::reap_and_release(self.claim, || try_wait(child), is_echild) {
            Ok(Some(status)) => {
                self.released = true;
                Reap::Settled(Ok(status))
            }
            Err(e) if is_echild(&e) => {
                self.released = true;
                Reap::Settled(Err(e))
            }
            Ok(None) => Reap::Running,
            Err(e) => Reap::Unconfirmed(e),
        }
    }

    /// The end of [`Waiter::reap_unconfirmed`]'s retries: kill the group under
    /// the still-held claim, release it unless the kill was denied, and say
    /// why the wait failed and what became of the kill.
    #[cfg(unix)]
    fn give_up_unconfirmed(
        &mut self,
        failures: usize,
        last: std::io::Error,
        kill: impl FnOnce(OwnedPid) -> GroupKill,
    ) -> std::io::Error {
        let pid = self.claim.pid();
        let kill = kill(self.claim);
        tracing::warn!(
            pid,
            failures,
            error = %last,
            claim_kept = !kill.settled(),
            "shell: try_wait keeps failing; gave up the wait: {}",
            kill.describe()
        );
        if kill.settled() {
            // After the kill, never before: the claim is what kept the number ours.
            self.release();
        }
        std::io::Error::other(UnconfirmedExit {
            failures,
            kill,
            last,
        })
    }

    /// After [`Waiter::reap_unconfirmed`] gave up without a kill: keep trying,
    /// on a slow pace, until the reap is confirmed (`Ok(Some)` or `ECHILD`,
    /// the claim leaving the table under the lock as before) or the group is
    /// killed under the still-held claim, or the number is found not to be
    /// ours — then release. No path here releases on anything less (#3007).
    ///
    /// Runs detached; a runtime shutdown that drops it hands over to `Drop`,
    /// which tries the group kill once more and releases only if it lands —
    /// a denied kill there keeps the claim and leaks the `Child` (module
    /// docs; the hand-off is spent), so this path never releases on less
    /// either.
    ///
    /// Logs the first denied kill at `warn` and the rest at `debug`: a
    /// long-running `sudo` job would otherwise log every 30 s.
    #[cfg(unix)]
    async fn linger(
        mut self,
        pace: Pace,
        mut try_wait: impl FnMut(&mut tokio::process::Child) -> std::io::Result<Option<ExitStatus>>,
        mut kill: impl FnMut(OwnedPid) -> GroupKill,
    ) {
        let claim = self.claim;
        let mut pause = pace.initial;
        let mut denied = 0usize;
        loop {
            tokio::time::sleep(pause).await;
            pause = pace.grow(pause);
            match self.try_reap(&mut try_wait) {
                Reap::Settled(_) => {
                    tracing::info!(
                        pid = claim.pid(),
                        "shell: lingering child reaped; claim released"
                    );
                    return;
                }
                // Not reaped: the claim is still ours, so a kill is safe.
                Reap::Running | Reap::Unconfirmed(_) => {
                    let outcome = kill(claim);
                    if outcome.settled() {
                        tracing::info!(
                            pid = claim.pid(),
                            "shell: lingering claim released: {}",
                            outcome.describe()
                        );
                        self.release();
                        return;
                    }
                    denied += 1;
                    if denied == 1 {
                        tracing::warn!(
                            pid = claim.pid(),
                            next_in = ?pause,
                            "shell: lingering group could not be killed; keeping the claim until it exits"
                        );
                    } else {
                        tracing::debug!(
                            pid = claim.pid(),
                            denied,
                            next_in = ?pause,
                            "shell: lingering group still could not be killed; keeping the claim"
                        );
                    }
                }
            }
        }
    }
}

/// The real group kill, `SIGKILL` under the claim.
#[cfg(unix)]
fn kill_group(claim: OwnedPid) -> GroupKill {
    super::run::try_signal_group(claim, super::run::SIGKILL_NUM)
}

/// `ECHILD`: the child is no longer ours to wait for.
#[cfg(unix)]
fn is_echild(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(libc::ECHILD)
}

/// The outcome of one [`Waiter::try_reap`].
#[cfg(unix)]
enum Reap {
    /// Reaped, or `ECHILD`; the claim is gone.
    Settled(std::io::Result<ExitStatus>),
    /// Confirmed still running; the claim is held.
    Running,
    /// `try_wait` failed; the child may be alive and the claim is held.
    Unconfirmed(std::io::Error),
}

impl Waiter {
    /// `Drop`'s group kill under the still-held claim. `true` when no
    /// retry is needed, in `signal_group`'s sense.
    #[cfg(unix)]
    fn kill_group_on_drop(&self) -> bool {
        #[cfg(test)]
        if let Some(Ok(mut seen)) = self.drop_signals.as_ref().map(|s| s.lock()) {
            seen.push(super::run::SIGKILL_NUM);
        }
        #[cfg(test)]
        if self.deny_drop_kill {
            return false;
        }
        kill_group(self.claim).settled()
    }

    /// `Drop`'s denied kill: give the `Child` and its still-held claim to a
    /// detached [`Waiter::linger`] on the current runtime, which reaps it
    /// once it exits (or kills it once a kill lands) and only then releases.
    /// `false` when there is no runtime here or this waiter was already
    /// handed off once; the caller then leaks the `Child`.
    #[cfg(unix)]
    fn hand_off_to_linger(&mut self) -> bool {
        if self.handed_off {
            return false;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        // SAFETY: `child` is taken exactly once, and `Drop::drop` returns
        // right after this without touching `self.child` again.
        let child = unsafe { std::mem::ManuallyDrop::take(&mut self.child) };
        let mut heir = Waiter::new(child, self.claim);
        // Spent before the spawn: a shutdown that drops the task unpolled
        // reaches `Drop` again, which must leak rather than re-hand.
        heir.handed_off = true;
        #[cfg(test)]
        let deny = self.deny_drop_kill;
        #[cfg(test)]
        {
            heir.deny_drop_kill = deny;
            heir.hand_offs = std::sync::Arc::clone(&self.hand_offs);
            heir.hand_offs
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        let kill = move |c: OwnedPid| {
            #[cfg(test)]
            if deny {
                return GroupKill::Denied;
            }
            kill_group(c)
        };
        rt.spawn(heir.linger(
            LINGER_PACE,
            |c: &mut tokio::process::Child| c.try_wait(),
            kill,
        ));
        true
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        // A child dropped before its exit was handled (abort, shutdown, a
        // task never polled, a lingering waiter) is killed by nothing else:
        // `kill_on_drop` is off on Unix, and once the claim is gone
        // `ShellState`'s backstop can no longer reach the group. So kill it
        // here, while the claim is live.
        //
        // `id()` is `None` once tokio reaped the child, and a reaped number
        // is never signalled. `Some` does not prove the number is still ours
        // (#3021): something else may have reaped it. That is decided in
        // `signal_group`, which asks the kernel under the ownership lock and
        // refuses on `ECHILD`. Decided there, not with an "unconfirmed" flag
        // here, because no flag is set until a failing `try_wait` notices,
        // and because `/kill`, cancel and quit need the same answer.
        #[cfg(unix)]
        if !self.released && self.child.id().is_some() && !self.kill_group_on_drop() {
            // Denied: the group may live on, so the claim stays. Nobody reads
            // the pipes any more; close them so the child sees EOF / EPIPE
            // and is not held open by us.
            drop(self.child.stdin.take());
            drop(self.child.stdout.take());
            drop(self.child.stderr.take());
            // The hook means "the child drops now"; on both paths it does not.
            #[cfg(test)]
            std::mem::forget(std::mem::take(&mut self._before_child_drop));
            if self.hand_off_to_linger() {
                return;
            }
            // No runtime to reap it: leak the `Child` so nothing frees the
            // number under a claim that still says "ours" (#3007).
            tracing::warn!(
                pid = self.claim.pid(),
                "shell: dropped waiter's group could not be killed and no runtime can reap it; keeping the claim and leaving the child unreaped"
            );
            return;
        }
        // Before the `Child` drops: tokio may reap it then (Windows: kill it).
        self.release();
        #[cfg(all(test, unix))]
        drop(std::mem::take(&mut self._before_child_drop));
        // SAFETY: dropped exactly once, here, and never touched again.
        unsafe { std::mem::ManuallyDrop::drop(&mut self.child) };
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

#[cfg(all(test, unix))]
#[path = "reap_ownership_tests.rs"]
mod ownership_tests;
