//! What `mur daemon status` says (#3282).
//!
//! The lock file alone proves little: it outlives a crashed daemon, and its heartbeat is written
//! by a task of its own, so it stays fresh while the loop that serves dispatch requests is dead.
//! The verdict therefore also reads that loop's heartbeat, with the classifier agents use.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use mur_track::daemon_heartbeat::{DaemonHeartbeat, DaemonState};
use serde::Deserialize;

use crate::daemon::LOCK_HEARTBEAT_STALE_SECS;

/// Startup checks run before the loops first beat, so a daemon this young is not judged on them.
const STARTUP_GRACE_SECS: i64 = 60;

/// The parts of `murmurd.lock` the verdict needs. Timestamps are optional so that a lock from
/// another build still reports its pid.
#[derive(Deserialize)]
struct Lock {
    pid: u32,
    started_at: Option<DateTime<Utc>>,
    heartbeat_at: Option<DateTime<Utc>>,
}

/// The status line. `dispatch_beat` is the body of `daemon-heartbeat/heartbeat.json`, if any;
/// `stale_secs` is `fleet_dispatch.heartbeat_stale_secs`.
pub(super) fn describe(
    lock: &str,
    pid_alive: impl Fn(u32) -> bool,
    dispatch_beat: Option<&str>,
    stale_secs: u64,
    now: DateTime<Utc>,
) -> Result<String> {
    let lock: Lock = serde_json::from_str(lock).context("murmurd.lock is not valid")?;
    let pid = lock.pid;
    let age = |at: Option<DateTime<Utc>>| at.map(|at| now.signed_duration_since(at).num_seconds());
    let lock_age = age(lock.heartbeat_at);
    let lock_fresh = lock_age.is_some_and(|a| a < LOCK_HEARTBEAT_STALE_SECS);

    // A fresh beat also counts as up: a sandboxed caller may not be allowed to probe the pid.
    if !pid_alive(pid) && !lock_fresh {
        return Ok(format!(
            "murmurd not running (stale lock: pid {pid} is gone). Start it with `mur daemon start`"
        ));
    }

    let beat = lock
        .heartbeat_at
        .map_or_else(|| "unknown".into(), |at| at.to_rfc3339());
    let starting = age(lock.started_at).is_some_and(|a| a < STARTUP_GRACE_SECS);
    let problem = if starting {
        None
    } else if !lock_fresh {
        Some(match lock_age {
            Some(a) => format!("its last heartbeat is {a}s old, so it may be hung. {RESTART}"),
            None => format!("its lock file has no heartbeat. {RESTART}"),
        })
    } else {
        dispatch_problem(&DaemonHeartbeat::classify(dispatch_beat, stale_secs, now))
    };
    Ok(match problem {
        None => format!("murmurd running (pid {pid}, last heartbeat {beat})"),
        Some(p) => format!("murmurd degraded (pid {pid}, last heartbeat {beat}): {p}"),
    })
}

const RESTART: &str = "Restart it with `mur daemon restart`";

fn dispatch_problem(state: &DaemonState) -> Option<String> {
    Some(match state {
        DaemonState::Serving => return None,
        DaemonState::Absent => {
            format!("fleet dispatch has no readable heartbeat. {RESTART}")
        }
        DaemonState::Stale { age_secs } => format!(
            "fleet dispatch last reported {age_secs}s ago, so fleets that agents ask for do not \
             start. {RESTART}"
        ),
        DaemonState::FutureDated { ahead_secs } => format!(
            "the fleet dispatch heartbeat is dated {ahead_secs}s in the future. Check the system \
             clock"
        ),
        DaemonState::TooOld { .. } => {
            format!("it runs an older build than this `mur`. {RESTART}")
        }
        DaemonState::TooNew { .. } => {
            "it runs a newer build than this `mur`. Update this `mur`".into()
        }
        DaemonState::NotServing => {
            "it cannot read config.yaml, so fleets that agents ask for do not start. Fix the file"
                .into()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    const STALE: u64 = 60;
    const PID: u32 = 42;

    fn lock(now: DateTime<Utc>, started: i64, beat: i64) -> String {
        serde_json::json!({
            "pid": PID,
            "started_at": now - Duration::seconds(started),
            "heartbeat_at": now - Duration::seconds(beat),
        })
        .to_string()
    }

    fn beat(now: DateTime<Utc>, age: i64, swept: bool) -> String {
        let at = now - Duration::seconds(age);
        serde_json::to_string(&DaemonHeartbeat::current(PID, at, swept.then_some(at))).unwrap()
    }

    fn status(lock: &str, alive: bool, beat: Option<&str>, now: DateTime<Utc>) -> String {
        describe(lock, |_| alive, beat, STALE, now).unwrap()
    }

    #[test]
    fn healthy_daemon_is_running() {
        let now = Utc::now();
        let out = status(&lock(now, 900, 5), true, Some(&beat(now, 2, true)), now);
        assert!(out.starts_with("murmurd running (pid 42, "), "{out}");
    }

    /// The incident: the lock heartbeat stayed fresh for hours after fleet dispatch had died.
    #[test]
    fn stale_dispatch_heartbeat_is_not_a_plain_running() {
        let now = Utc::now();
        let out = status(&lock(now, 9000, 5), true, Some(&beat(now, 3600, true)), now);
        assert!(out.starts_with("murmurd degraded"), "{out}");
        assert!(out.contains("3600s ago"), "{out}");
        assert!(out.contains("mur daemon restart"), "{out}");
    }

    #[test]
    fn missing_dispatch_heartbeat_is_degraded_only_after_startup() {
        let now = Utc::now();
        assert!(status(&lock(now, 5, 5), true, None, now).starts_with("murmurd running"));
        assert!(status(&lock(now, 900, 5), true, None, now).starts_with("murmurd degraded"));
    }

    /// The lock is rewritten every 10 s whatever the dispatch window is set to.
    #[test]
    fn a_short_dispatch_window_does_not_judge_the_lock_heartbeat() {
        let now = Utc::now();
        let out = describe(
            &lock(now, 900, 9),
            |_| true,
            Some(&beat(now, 1, true)),
            4,
            now,
        )
        .unwrap();
        assert!(out.starts_with("murmurd running"), "{out}");
    }

    #[test]
    fn unreadable_config_is_degraded() {
        let now = Utc::now();
        let out = status(&lock(now, 900, 5), true, Some(&beat(now, 2, false)), now);
        assert!(out.starts_with("murmurd degraded"), "{out}");
        assert!(out.contains("config.yaml"), "{out}");
    }

    #[test]
    fn dead_pid_with_an_old_lock_is_not_running() {
        let now = Utc::now();
        let out = status(&lock(now, 9000, 600), false, None, now);
        assert!(out.starts_with("murmurd not running"), "{out}");
    }

    #[test]
    fn live_pid_with_an_old_lock_heartbeat_is_degraded() {
        let now = Utc::now();
        let out = status(&lock(now, 9000, 600), true, Some(&beat(now, 2, true)), now);
        assert!(out.starts_with("murmurd degraded"), "{out}");
        assert!(out.contains("600s old"), "{out}");
    }

    #[test]
    fn a_pid_that_cannot_be_probed_does_not_hide_a_live_daemon() {
        let now = Utc::now();
        let out = status(&lock(now, 900, 5), false, Some(&beat(now, 2, true)), now);
        assert!(out.starts_with("murmurd running"), "{out}");
    }

    #[test]
    fn malformed_lock_is_an_error() {
        assert!(describe("nope", |_| true, None, STALE, Utc::now()).is_err());
    }
}
