//! Restart long-lived daemon loops that die (#3282).
//!
//! A panic ends only the tokio task or thread it happens in. The process stays up and keeps
//! refreshing `murmurd.lock`, so before this module a dead loop (fleet autorun, dispatch) stayed
//! dead until someone restarted the daemon. Every loop that should live as long as the daemon is
//! started through here; one-shot work is not.

use std::any::Any;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use tokio::task::JoinHandle;

/// Wait before the first restart; doubles for each further death.
const BACKOFF_MIN: Duration = Duration::from_secs(1);
/// Longest wait between restarts. A run that lasts this long counts as recovered and resets the
/// wait to [`BACKOFF_MIN`].
const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// Run `make()` for the life of the daemon: restart it whenever it panics or returns.
///
/// Each restart starts from a fresh future, so state kept inside the loop is lost. Anything that
/// must exist only once per process (a leaked watcher) belongs outside `make`.
pub fn spawn<F, Fut>(name: &'static str, make: F) -> JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(run(name, Backoff::default(), OnReturn::Restart, make))
}

/// Like [`spawn`], but a normal return means the loop finished on purpose (it was told to shut
/// down), so only a panic restarts it.
pub fn spawn_until_done<F, Fut>(name: &'static str, make: F) -> JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(run(name, Backoff::default(), OnReturn::Stop, make))
}

/// [`spawn`] for a loop that blocks and so needs its own OS thread.
pub fn spawn_thread(
    name: &'static str,
    body: impl FnMut() + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || run_blocking(name, Backoff::default(), body))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OnReturn {
    Restart,
    Stop,
}

async fn run<F, Fut>(name: &'static str, mut backoff: Backoff, on_return: OnReturn, mut make: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = ()>,
{
    loop {
        let started = Instant::now();
        // `make()` runs inside the guarded future, so a panic while building the loop counts too.
        let ended = AssertUnwindSafe(async { make().await })
            .catch_unwind()
            .await;
        if ended.is_ok() && on_return == OnReturn::Stop {
            return;
        }
        let wait = backoff.after(started.elapsed());
        log_death(name, ended, wait);
        tokio::time::sleep(wait).await;
    }
}

fn run_blocking(name: &'static str, mut backoff: Backoff, mut body: impl FnMut()) {
    loop {
        let started = Instant::now();
        let ended = catch_unwind(AssertUnwindSafe(&mut body));
        let wait = backoff.after(started.elapsed());
        log_death(name, ended, wait);
        std::thread::sleep(wait);
    }
}

fn log_death(name: &str, ended: Result<(), Box<dyn Any + Send>>, wait: Duration) {
    let restart_in_secs = wait.as_secs();
    match ended {
        Ok(()) => tracing::error!(
            task = name,
            restart_in_secs,
            "daemon task exited; restarting"
        ),
        Err(payload) => tracing::error!(
            task = name,
            restart_in_secs,
            panic = panic_message(payload.as_ref()),
            "daemon task panicked; restarting"
        ),
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload")
}

#[derive(Debug, Clone)]
struct Backoff {
    min: Duration,
    max: Duration,
    next: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new(BACKOFF_MIN, BACKOFF_MAX)
    }
}

impl Backoff {
    fn new(min: Duration, max: Duration) -> Self {
        Self {
            min,
            max,
            next: min,
        }
    }

    /// How long to wait after a run that lasted `ran_for`.
    fn after(&mut self, ran_for: Duration) -> Duration {
        if ran_for >= self.max {
            self.next = self.min;
        }
        let wait = self.next;
        self.next = (wait * 2).min(self.max);
        wait
    }
}

#[cfg(test)]
#[path = "supervise_tests.rs"]
mod tests;
