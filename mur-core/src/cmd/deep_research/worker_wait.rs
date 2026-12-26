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

/// Each look at a worker that is not up yet spawns `launchctl` / `systemctl`
/// and usually `ps`, so it is not worth looking more often than this.
const POLL: Duration = Duration::from_secs(1);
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
    // `is_agent_running` cannot see a worker there, so the wait could only
    // ever time out. Say so before starting anything.
    if cfg!(not(unix)) {
        bail!("cannot start worker {name}: deep research needs unix sockets to reach its workers");
    }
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

/// How the wait ended. Workers are named by index.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    AllUp,
    Refused(usize, String),
    Exited(usize),
    /// Every worker that was still not up.
    TimedOut(Vec<usize>),
}

/// Wait for every worker. They start in parallel, so they share one window,
/// and the first one that fails ends the wait for all of them.
pub(super) fn wait_until_up(mur_home: &Path, workers: &[StartedWorker]) -> Result<()> {
    let begun = Instant::now();
    let names = |ids: &[usize]| {
        ids.iter()
            .map(|&i| workers[i].name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let verdict = wait_all(
        workers.len(),
        |i| probe(mur_home, &workers[i]),
        || begun.elapsed(),
        std::thread::sleep,
        |ids| {
            println!(
                "still starting: {}; waiting up to {SLOW_START_WAIT_SECS}s.{}",
                names(ids),
                start::KEYCHAIN_HINT
            );
        },
        Duration::from_secs(SLOW_START_WAIT_SECS),
    );
    match verdict {
        Verdict::AllUp => Ok(()),
        Verdict::Refused(i, why) => {
            bail!("worker {} refused to start:\n{why}", workers[i].name)
        }
        Verdict::Exited(i) => {
            let name = &workers[i].name;
            bail!("worker {name} exited before it came up; run `mur agent start {name}` to see why")
        }
        Verdict::TimedOut(ids) => bail!(
            "still starting after {SLOW_START_WAIT_SECS}s: {}; \
             check `mur agent status`, then ask again once they are running.{}",
            names(&ids),
            start::KEYCHAIN_HINT
        ),
    }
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

/// A worker that is not up yet.
struct Pending {
    id: usize,
    last_look: Duration,
    no_process: Duration,
}

/// Look at every pending worker each round, so one slow worker cannot hide
/// another's failure. `elapsed` is the time since the shared window opened.
fn wait_all(
    count: usize,
    mut probe: impl FnMut(usize) -> Probe,
    elapsed: impl Fn() -> Duration,
    mut sleep: impl FnMut(Duration),
    mut notice: impl FnMut(&[usize]),
    window: Duration,
) -> Verdict {
    let opened = elapsed();
    let mut pending: Vec<Pending> = (0..count)
        .map(|id| Pending {
            id,
            last_look: opened,
            no_process: Duration::ZERO,
        })
        .collect();
    let mut noticed = false;
    loop {
        let mut still = Vec::with_capacity(pending.len());
        let mut alive = Vec::new();
        for mut w in pending {
            let seen = probe(w.id);
            let now = elapsed();
            match seen {
                Probe::Up => continue,
                Probe::Refused(why) => return Verdict::Refused(w.id, why),
                Probe::NoProcess => {
                    w.no_process += now.saturating_sub(w.last_look);
                    if w.no_process >= NO_PROCESS_GRACE {
                        return Verdict::Exited(w.id);
                    }
                }
                Probe::Starting => alive.push(w.id),
            }
            w.last_look = now;
            still.push(w);
        }
        pending = still;
        if pending.is_empty() {
            return Verdict::AllUp;
        }
        let now = elapsed();
        if now >= window {
            return Verdict::TimedOut(pending.iter().map(|w| w.id).collect());
        }
        if !noticed && !alive.is_empty() && now >= NOTICE_AFTER {
            notice(&alive);
            noticed = true;
        }
        sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const WINDOW: Duration = Duration::from_secs(SLOW_START_WAIT_SECS);

    /// Drive `wait_all` on a fake clock; `at(worker, second)` scripts what
    /// each look shows. Returns the verdict, the second it was reached, and
    /// the workers named by each notice.
    fn run(count: usize, at: impl Fn(usize, u64) -> Probe) -> (Verdict, u64, Vec<Vec<usize>>) {
        let clock = Cell::new(Duration::ZERO);
        let notices = RefCell::new(Vec::new());
        let verdict = wait_all(
            count,
            |i| at(i, clock.get().as_secs()),
            || clock.get(),
            |d| clock.set(clock.get() + d),
            |ids| notices.borrow_mut().push(ids.to_vec()),
            WINDOW,
        );
        (verdict, clock.get().as_secs(), notices.into_inner())
    }

    fn up_from(second: u64, t: u64) -> Probe {
        if t >= second {
            Probe::Up
        } else {
            Probe::Starting
        }
    }

    #[test]
    fn a_live_worker_outlasts_several_keychain_prompts() {
        let (verdict, at, notices) = run(1, |_, t| up_from(95, t));
        assert_eq!(verdict, Verdict::AllUp);
        assert_eq!(at, 95);
        assert_eq!(notices, [[0]]);
    }

    #[test]
    fn a_dead_worker_fails_after_the_grace_not_the_window() {
        let (verdict, at, notices) = run(1, |_, _| Probe::NoProcess);
        assert_eq!(verdict, Verdict::Exited(0));
        assert_eq!(at, NO_PROCESS_GRACE.as_secs());
        assert!(notices.is_empty());
    }

    #[test]
    fn a_respawn_gap_inside_the_grace_is_survived() {
        let (verdict, ..) = run(1, |_, t| match t {
            0..=8 => Probe::NoProcess,
            _ => up_from(60, t),
        });
        assert_eq!(verdict, Verdict::AllUp);
    }

    #[test]
    fn a_crash_loop_spends_the_grace_instead_of_resetting_it() {
        // Alive 2s, gone 8s, repeating: no single gap reaches the grace.
        let (verdict, at, _) = run(1, |_, t| {
            if t % 10 < 2 {
                Probe::Starting
            } else {
                Probe::NoProcess
            }
        });
        assert_eq!(verdict, Verdict::Exited(0));
        assert!(at < 20, "gave up at {at}s");
    }

    #[test]
    fn a_refusal_behind_a_slow_worker_is_reported_at_once() {
        let (verdict, at, _) = run(2, |i, t| match i {
            0 => up_from(120, t),
            _ if t >= 2 => Probe::Refused("bad pin".into()),
            _ => Probe::Starting,
        });
        assert_eq!(verdict, Verdict::Refused(1, "bad pin".into()));
        assert_eq!(at, 2);
    }

    #[test]
    fn a_crash_behind_a_slow_worker_fails_after_its_own_grace() {
        let (verdict, at, _) = run(2, |i, t| match i {
            0 => up_from(235, t),
            _ if t >= 2 => Probe::NoProcess,
            _ => Probe::Starting,
        });
        assert_eq!(verdict, Verdict::Exited(1));
        assert!(at <= 2 + NO_PROCESS_GRACE.as_secs(), "gave up at {at}s");
    }

    #[test]
    fn a_worker_that_came_up_is_not_looked_at_again() {
        let looks = Cell::new(0);
        let (verdict, at, _) = run(2, |i, t| {
            if i == 0 {
                looks.set(looks.get() + 1);
                return Probe::Up;
            }
            up_from(30, t)
        });
        assert_eq!(verdict, Verdict::AllUp);
        assert_eq!(at, 30);
        assert_eq!(looks.get(), 1);
    }

    #[test]
    fn hung_workers_share_one_window_and_only_they_are_named() {
        let (verdict, at, notices) = run(3, |i, _| match i {
            1 => Probe::Up,
            _ => Probe::Starting,
        });
        assert_eq!(verdict, Verdict::TimedOut(vec![0, 2]));
        assert_eq!(at, WINDOW.as_secs());
        assert_eq!(notices, [[0, 2]]);
    }

    #[test]
    fn nothing_started_means_nothing_to_wait_for() {
        let (verdict, at, _) = run(0, |_, _| Probe::NoProcess);
        assert_eq!(verdict, Verdict::AllUp);
        assert_eq!(at, 0);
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
