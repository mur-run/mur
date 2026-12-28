//! Confirmation half of `mur agent restart` — the "did it come back?" part.
//!
//! The runtime writes `running.lock` only after it has applied its sandbox and
//! loaded its model, so a cold start can take minutes with the process alive
//! the whole time. A fixed confirmation window has to choose between declaring
//! a slow-but-healthy agent dead and stalling forever on a hung one. The middle
//! path taken here: only kick the service when no runnable fresh process exists
//! (the agent is genuinely not coming back), and when one does exist, keep
//! waiting — bounded, and failing fast if it dies.
//!
//! `launchctl kickstart -k` / `systemctl restart` kills the current instance,
//! so kicking a cold-starting agent restarts the clock from zero — the exact
//! thing that made a slow cold start look like a failed restart in the field
//! ([[mem:gotcha_restart_confirm_window_slow_startup]]).

use std::path::Path;
use std::process::Command;
use std::time::Instant;

use mur_common::LockFile;
use mur_common::startup_override::{RESPAWN_WAIT_SECS, SLOW_START_WAIT_SECS};

use super::restart::{Launcher, RestartNote, poll_new_lock};

/// Short window after an active kick / direct re-spawn. The passive wait
/// already absorbed the service manager's worst-case latency; this one only
/// needs to cover a fresh start.
const RETRY_WAIT_SECS: u64 = 30;
/// One step of the liveness-gated poll: how often the fresh pid is rechecked.
const RUNNABLE_POLL_SECS: u64 = 5;

/// Wait for a restarted agent's fresh `running.lock`, kicking the service only
/// when the agent is genuinely not coming back.
///
/// `old_pid`: the pid that was stopped; `None` (a plain start) means any lock
/// naming a live pid is fresh. `deadline` clips every window, so the total
/// wait never passes it (the override acknowledgement window).
///
/// Returns the fresh lock's pid and the whole lock once it appears, or `None`
/// when the agent could not be confirmed within the combined windows.
pub(super) fn wait_for_confirmed_lock(
    lock_path: &Path,
    old_pid: Option<u32>,
    launcher: &mut dyn Launcher,
    deadline: Option<Instant>,
    note: &mut dyn FnMut(RestartNote),
) -> anyhow::Result<Option<(u32, LockFile)>> {
    confirm_after(
        RESPAWN_WAIT_SECS,
        lock_path,
        old_pid,
        launcher,
        deadline,
        note,
    )
}

/// [`wait_for_confirmed_lock`] with the passive window as a parameter, so a
/// test need not sit through it.
fn confirm_after(
    passive_secs: u64,
    lock_path: &Path,
    old_pid: Option<u32>,
    launcher: &mut dyn Launcher,
    deadline: Option<Instant>,
    note: &mut dyn FnMut(RestartNote),
) -> anyhow::Result<Option<(u32, LockFile)>> {
    let secs = |s: u64| clip(s, deadline);
    // Passive: launchd KeepAlive=true respawns on process exit; wait for the
    // new lock to appear.
    let mut new_lock = poll_new_lock(lock_path, old_pid, secs(passive_secs));

    if new_lock.is_none() {
        // A runnable fresh process that has not written its lock yet is a slow
        // cold start, not a failure. Kicking / re-spawning it would kill the
        // in-progress start and restart the clock. Give it real time instead —
        // whether the fresh process is the service manager's or one we
        // pre-spawned directly (no service unit).
        if let Some(pid) = launcher.fresh_pid(old_pid) {
            new_lock = follow_fresh(
                pid,
                launcher,
                lock_path,
                old_pid,
                secs(SLOW_START_WAIT_SECS),
            );
        }

        // No runnable process (or the slow start gave up): the agent is not
        // coming back on its own. Kick the service, or re-spawn directly. A
        // service-manager-tracked zombie counts as not-runnable here, so it is
        // kicked instead of being mistaken for a cold start.
        if new_lock.is_none()
            && let Some(why) = launcher.exited_early()
        {
            note(RestartNote::Failure(why));
            return Ok(None);
        }
        if new_lock.is_none() && !expired(deadline) {
            // A kick / fresh spawn is a cold start from zero: give the fresh
            // process the same liveness-gated slow-start window. Only when no
            // fresh pid is known (e.g. the kick raced the service manager's
            // bookkeeping) fall back to the short fixed window.
            new_lock = match launcher.kick(note)? {
                Some(pid) => follow_fresh(
                    pid,
                    launcher,
                    lock_path,
                    old_pid,
                    secs(SLOW_START_WAIT_SECS),
                ),
                None => poll_new_lock(lock_path, old_pid, secs(RETRY_WAIT_SECS)),
            };
        }
    }

    Ok(new_lock.map(|l| (l.pid, l)))
}

/// `secs`, or less so the window ends by `deadline`.
fn clip(secs: u64, deadline: Option<Instant>) -> u64 {
    match deadline {
        Some(d) => secs.min(d.saturating_duration_since(Instant::now()).as_secs()),
        None => secs,
    }
}

fn expired(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|d| Instant::now() >= d)
}

/// Poll the lock while `pid`, or a successor the service manager has already
/// started, is coming up. When `pid` dies the service manager may respawn it
/// before we look; kicking then would kill that new start. All of them share
/// one window of `secs`, so a crash loop cannot extend it.
fn follow_fresh(
    pid: u32,
    launcher: &dyn Launcher,
    lock_path: &Path,
    old_pid: Option<u32>,
    secs: u64,
) -> Option<LockFile> {
    let deadline = Instant::now() + std::time::Duration::from_secs(secs);
    let mut fresh = Some(pid);
    while fresh.is_some() && !expired(Some(deadline)) {
        let left = clip(secs, Some(deadline));
        if let Some(l) = poll_while_runnable(fresh, lock_path, old_pid, left) {
            return Some(l);
        }
        fresh = launcher.fresh_pid(old_pid);
    }
    None
}

/// Poll the lock, but only while `fresh_pid` is a runnable fresh process.
/// Fails fast on a dead process instead of burning the whole window.
fn poll_while_runnable(
    fresh_pid: Option<u32>,
    lock_path: &Path,
    old_pid: Option<u32>,
    secs: u64,
) -> Option<LockFile> {
    let deadline = Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        let step =
            RUNNABLE_POLL_SECS.min(deadline.saturating_duration_since(Instant::now()).as_secs());
        if let Some(l) = poll_new_lock(lock_path, old_pid, step) {
            return Some(l);
        }
        if Instant::now() >= deadline {
            return None;
        }
        if !fresh_pid.is_some_and(|pid| Some(pid) != old_pid && pid_runnable(pid)) {
            return None;
        }
    }
}

/// A runnable process that may still write `name`'s lock: the service
/// manager's, or `direct_pid` when the caller spawned one. Never `old_pid`.
pub(super) fn fresh_pid(name: &str, direct_pid: Option<u32>, old_pid: Option<u32>) -> Option<u32> {
    [managed_pid(name), direct_pid]
        .into_iter()
        .flatten()
        .find(|pid| Some(*pid) != old_pid && pid_runnable(*pid))
}

/// The pid the service manager currently tracks for `name`, if any.
#[cfg(target_os = "macos")]
pub(super) fn managed_pid(name: &str) -> Option<u32> {
    let uid = unsafe { libc::getuid() };
    let out = Command::new("launchctl")
        .args(["print", &format!("gui/{uid}/run.mur.agent.{name}")])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    s.lines()
        .find_map(|l| l.trim().strip_prefix("pid = "))
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|pid| *pid != 0)
}

#[cfg(target_os = "linux")]
pub(super) fn managed_pid(name: &str) -> Option<u32> {
    let out = Command::new("systemctl")
        .args([
            "--user",
            "show",
            &format!("mur-agent-{name}"),
            "-p",
            "MainPID",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    s.strip_prefix("MainPID=")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|pid| *pid != 0)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn managed_pid(_name: &str) -> Option<u32> {
    None
}

/// `kill(pid, 0)` alone cannot tell a zombie from a running process; a process
/// state of `Z` is a zombie, and anything else with a state is alive enough to
/// eventually write a lock. Fail open on a probe hiccup — never kick a healthy
/// cold-starting agent because `ps` misbehaved; the slow-start window is
/// bounded, so a wrongly-"runnable" zombie still gets kicked at the end.
///
/// A pid the kernel does not know is settled first, without `ps`: `ps -p` on a
/// missing pid exits non-zero, which the fail-open arm would read as alive, and
/// an agent sandbox may not be allowed to run `ps` at all.
pub(super) fn pid_runnable(pid: u32) -> bool {
    if pid_gone(pid) {
        return false;
    }
    match Command::new("ps")
        .args(["-o", "state=", "-p", &pid.to_string()])
        .output()
    {
        Ok(o) if o.status.success() => ps_state_runnable(&String::from_utf8_lossy(&o.stdout)),
        _ => true,
    }
}

/// No such process. Any other `kill(pid, 0)` error (`EPERM`) is not proof.
#[cfg(unix)]
fn pid_gone(pid: u32) -> bool {
    // SAFETY: signal 0 delivers nothing; it only checks the pid.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(not(unix))]
fn pid_gone(_pid: u32) -> bool {
    false
}

/// Parse `ps -o state=` output: a state other than `Z` (zombie) on a live
/// process means it can still write a lock. Empty output = no such process.
fn ps_state_runnable(state_out: &str) -> bool {
    let st = state_out.trim();
    !st.is_empty() && !st.starts_with('Z')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_state_zombie_is_not_runnable() {
        assert!(!ps_state_runnable("Z"));
    }

    #[test]
    fn ps_state_running_is_runnable() {
        assert!(ps_state_runnable("S"));
        assert!(ps_state_runnable("R+"));
        assert!(ps_state_runnable("U"));
    }

    #[cfg(unix)]
    #[test]
    fn a_reaped_process_is_not_runnable() {
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let pid = child.id();
        assert!(pid_runnable(pid));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!pid_runnable(pid));
    }

    #[test]
    fn ps_state_empty_means_no_such_process() {
        assert!(!ps_state_runnable(""));
    }

    #[test]
    fn poll_while_runnable_fails_closed_without_fresh_pid() {
        // Negative control: with no fresh pid the gate must give up in a
        // bounded time instead of burning the whole (slow-start) window —
        // a lock that never appears must not stall the caller.
        let lock =
            std::env::temp_dir().join(format!("mur-restart-confirm-none-{}", std::process::id()));
        let start = std::time::Instant::now();
        assert_eq!(poll_while_runnable(None, &lock, Some(1), 1), None);
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
    }

    /// The first fresh process is already dead; `successor` is what the
    /// service manager shows on the next look.
    #[cfg(unix)]
    struct Respawning {
        dead: u32,
        successor: Option<u32>,
        /// Written when the successor is seen, as its runtime would.
        lock: Option<(std::path::PathBuf, LockFile)>,
        looks: std::cell::Cell<u32>,
        kicks: u32,
    }

    #[cfg(unix)]
    impl Launcher for Respawning {
        fn stop(
            &mut self,
            old_pid: u32,
            _: std::time::Duration,
        ) -> Result<(), super::super::restart::StopFailed> {
            Err(super::super::restart::StopFailed { pid: old_pid })
        }
        fn start(&mut self) -> anyhow::Result<Option<u32>> {
            Ok(None)
        }
        fn kick(&mut self, _: &mut dyn FnMut(RestartNote)) -> anyhow::Result<Option<u32>> {
            self.kicks += 1;
            // A dead pid: the post-kick wait ends at its first liveness check.
            Ok(Some(self.dead))
        }
        fn fresh_pid(&self, _: Option<u32>) -> Option<u32> {
            self.looks.set(self.looks.get() + 1);
            if self.looks.get() == 1 {
                return Some(self.dead);
            }
            if let Some((path, lock)) = &self.lock {
                std::fs::write(path, serde_json::to_vec(lock).unwrap()).unwrap();
            }
            self.successor
        }
    }

    #[cfg(unix)]
    fn dead_pid() -> u32 {
        let mut child = Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        child.id()
    }

    #[cfg(unix)]
    #[test]
    fn a_process_the_service_manager_already_respawned_is_not_kicked() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("running.lock");
        let me = std::process::id();
        let lock: LockFile = serde_json::from_value(serde_json::json!({
            "schema": 1, "uuid": "u", "name": "w", "pid": me, "ppid": 1,
            "started_at": "2026-10-23T00:00:00Z", "binary_version": "0.0.0",
            "transports": {"stdio": true, "unix_socket": null, "tcp": null},
            "card_digest": "d", "capabilities": [], "build_sha": "s", "proto_version": 1,
        }))
        .unwrap();
        let mut launcher = Respawning {
            dead: dead_pid(),
            successor: Some(me),
            lock: Some((path.clone(), lock)),
            looks: Default::default(),
            kicks: 0,
        };
        let got = confirm_after(0, &path, None, &mut launcher, None, &mut |_| {}).unwrap();
        assert_eq!(launcher.kicks, 0, "kicked a start that was in progress");
        assert_eq!(got.map(|(pid, _)| pid), Some(me));
    }

    #[cfg(unix)]
    #[test]
    fn a_dead_process_with_no_successor_is_kicked_once() {
        let tmp = tempfile::tempdir().unwrap();
        let mut launcher = Respawning {
            dead: dead_pid(),
            successor: None,
            lock: None,
            looks: Default::default(),
            kicks: 0,
        };
        let path = tmp.path().join("running.lock");
        let got = confirm_after(0, &path, None, &mut launcher, None, &mut |_| {}).unwrap();
        assert_eq!(launcher.kicks, 1);
        assert!(got.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn following_live_processes_that_never_lock_is_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let me = std::process::id();
        let launcher = Respawning {
            dead: me,
            successor: Some(me),
            lock: None,
            looks: Default::default(),
            kicks: 0,
        };
        let begun = Instant::now();
        let path = tmp.path().join("running.lock");
        assert_eq!(follow_fresh(me, &launcher, &path, None, 2), None);
        assert!(begun.elapsed() < std::time::Duration::from_secs(10));
    }
}
