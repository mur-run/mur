//! Wait for freshly started workers to answer on their socket.
//!
//! A runtime resolves its secrets before it binds the socket, and on macOS
//! each one can sit behind a Keychain prompt. A fixed window therefore reports
//! a healthy worker as failed. The wait here is gated on the process instead:
//! patient while it is alive, short once it is not.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use mur_common::startup_override::SLOW_START_WAIT_SECS;

use super::status::is_agent_running;
use crate::cmd::agent::start;

const POLL: Duration = Duration::from_millis(250);
/// Total time a worker may spend with no live process. Covers a service
/// manager's respawn gap. Cumulative, so a crash loop runs out of it instead
/// of resetting it with every short-lived attempt.
const NO_PROCESS_GRACE: Duration = Duration::from_secs(10);
/// How long to wait in silence before saying what the wait is for.
const NOTICE_AFTER: Duration = Duration::from_secs(5);

/// A worker this run started.
pub(super) struct StartedWorker {
    name: String,
    /// `None` when a service manager started the worker.
    direct_pid: Option<u32>,
    started_ms: u64,
}

pub(super) fn start_worker(name: &str) -> Result<StartedWorker> {
    // Before the start: a refusal can land before the wait first looks.
    let started_ms = start::now_unix_ms();
    let direct_pid = start::start_agent(name)?;
    Ok(StartedWorker {
        name: name.to_owned(),
        direct_pid,
        started_ms,
    })
}

/// What one look at a starting worker shows.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Probe {
    Up,
    Refused(String),
    Starting,
    NoProcess,
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Up,
    Refused(String),
    Exited,
    TimedOut,
}

/// Wait for every worker. They start in parallel, so they share one window.
pub(super) fn wait_until_up(mur_home: &Path, workers: &[StartedWorker]) -> Result<()> {
    let begun = Instant::now();
    let window = Duration::from_secs(SLOW_START_WAIT_SECS);
    for w in workers {
        let name = &w.name;
        let verdict = wait_one(
            || probe(mur_home, w),
            || begun.elapsed(),
            std::thread::sleep,
            || {
                println!(
                    "worker {name} is still starting; waiting up to {SLOW_START_WAIT_SECS}s.{}",
                    start::KEYCHAIN_HINT
                );
            },
            window,
        );
        match verdict {
            Verdict::Up => {}
            Verdict::Refused(why) => bail!("worker {name} refused to start:\n{why}"),
            Verdict::Exited => bail!(
                "worker {name} exited before it came up; run `mur agent start {name}` to see why"
            ),
            Verdict::TimedOut => bail!(
                "worker {name} is still starting after {SLOW_START_WAIT_SECS}s; \
                 check `mur agent status {name}`, then ask again once it is running.{}",
                start::KEYCHAIN_HINT
            ),
        }
    }
    Ok(())
}

fn probe(mur_home: &Path, w: &StartedWorker) -> Probe {
    if is_agent_running(mur_home, &w.name) {
        return Probe::Up;
    }
    let agent_home = mur_home.join("agents").join(&w.name);
    if let Some(r) = start::refusal_since(&agent_home, w.started_ms) {
        return Probe::Refused(r.message);
    }
    if start::starting_pid(&w.name, w.direct_pid).is_some() {
        Probe::Starting
    } else {
        Probe::NoProcess
    }
}

/// `elapsed` is the time since the shared window opened.
fn wait_one(
    mut probe: impl FnMut() -> Probe,
    elapsed: impl Fn() -> Duration,
    mut sleep: impl FnMut(Duration),
    mut notice: impl FnMut(),
    window: Duration,
) -> Verdict {
    let entered = elapsed();
    let mut last = entered;
    let mut no_process = Duration::ZERO;
    let mut noticed = false;
    loop {
        let seen = probe();
        let now = elapsed();
        match seen {
            Probe::Up => return Verdict::Up,
            Probe::Refused(why) => return Verdict::Refused(why),
            Probe::NoProcess => {
                no_process += now.saturating_sub(last);
                if no_process >= NO_PROCESS_GRACE {
                    return Verdict::Exited;
                }
            }
            Probe::Starting => {
                if !noticed && now.saturating_sub(entered) >= NOTICE_AFTER {
                    notice();
                    noticed = true;
                }
            }
        }
        last = now;
        if now >= window {
            return Verdict::TimedOut;
        }
        sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const WINDOW: Duration = Duration::from_secs(SLOW_START_WAIT_SECS);

    /// Drive `wait_one` on a fake clock. Returns the verdict, when it was
    /// reached, and how many notices were printed.
    fn run(from: Duration, at: impl Fn(Duration) -> Probe) -> (Verdict, Duration, usize) {
        let clock = Cell::new(from);
        let notices = Cell::new(0);
        let verdict = wait_one(
            || at(clock.get()),
            || clock.get(),
            |d| clock.set(clock.get() + d),
            || notices.set(notices.get() + 1),
            WINDOW,
        );
        (verdict, clock.get(), notices.get())
    }

    #[test]
    fn a_live_worker_outlasts_several_keychain_prompts() {
        let up_at = Duration::from_secs(95);
        let (verdict, at, notices) = run(Duration::ZERO, |t| {
            if t >= up_at {
                Probe::Up
            } else {
                Probe::Starting
            }
        });
        assert_eq!(verdict, Verdict::Up);
        assert_eq!(at, up_at);
        assert_eq!(notices, 1);
    }

    #[test]
    fn a_dead_worker_fails_after_the_grace_not_the_window() {
        let (verdict, at, notices) = run(Duration::ZERO, |_| Probe::NoProcess);
        assert_eq!(verdict, Verdict::Exited);
        assert_eq!(at, NO_PROCESS_GRACE);
        assert_eq!(notices, 0);
    }

    #[test]
    fn a_respawn_gap_inside_the_grace_is_survived() {
        let (verdict, ..) = run(Duration::ZERO, |t| match t.as_secs() {
            0..=8 => Probe::NoProcess,
            9..=60 => Probe::Starting,
            _ => Probe::Up,
        });
        assert_eq!(verdict, Verdict::Up);
    }

    #[test]
    fn a_crash_loop_spends_the_grace_instead_of_resetting_it() {
        // Alive 2s, gone 8s, repeating: no single gap reaches the grace.
        let (verdict, at, _) = run(Duration::ZERO, |t| {
            if t.as_secs() % 10 < 2 {
                Probe::Starting
            } else {
                Probe::NoProcess
            }
        });
        assert_eq!(verdict, Verdict::Exited);
        assert!(at < Duration::from_secs(20), "gave up at {at:?}");
    }

    #[test]
    fn a_refusal_ends_the_wait_at_once() {
        let (verdict, at, _) = run(Duration::ZERO, |_| Probe::Refused("bad pin".into()));
        assert_eq!(verdict, Verdict::Refused("bad pin".into()));
        assert_eq!(at, Duration::ZERO);
    }

    #[test]
    fn a_hung_worker_is_bounded_by_the_shared_window() {
        // The second worker's wait opens late but ends with the same window.
        let (verdict, at, _) = run(Duration::from_secs(200), |_| Probe::Starting);
        assert_eq!(verdict, Verdict::TimedOut);
        assert_eq!(at, WINDOW);
    }

    #[test]
    fn a_worker_already_up_when_the_window_is_spent_still_counts() {
        let (verdict, ..) = run(WINDOW, |_| Probe::Up);
        assert_eq!(verdict, Verdict::Up);
    }

    #[cfg(unix)]
    #[test]
    fn probe_follows_a_real_process_and_socket() {
        // Short path: a unix socket path is capped near 100 bytes.
        let home = tempfile::tempdir().unwrap();
        let name = "w";
        let agent_home = home.path().join("agents").join(name);
        std::fs::create_dir_all(&agent_home).unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let worker = StartedWorker {
            name: name.into(),
            direct_pid: Some(child.id()),
            started_ms: start::now_unix_ms(),
        };
        assert_eq!(probe(home.path(), &worker), Probe::Starting);

        let sock = std::os::unix::net::UnixListener::bind(agent_home.join("agent.sock")).unwrap();
        assert_eq!(probe(home.path(), &worker), Probe::Up);

        drop(sock);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(probe(home.path(), &worker), Probe::NoProcess);
    }
}
