//! Start an agent that `mur agent cli` / `murmur` was asked to open but is not
//! running (#1767). Opening a chat is an explicit request to talk to the
//! agent, so asking the user to run `mur agent start` first and retry is a
//! detour, most often hit right after a reboot or a MUR restart when the
//! concierge has no service unit to bring it back.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use mur_common::lock_file::{self, AgentStatusKind};
use mur_common::paths::AGENTS;

use crate::cmd::fleet::review::constants::RUNNING_LOCK;

/// How long to wait, after `mur agent start` returns, for the runtime to write
/// `running.lock`. `start` already waits a short confirm window; a heavy start
/// (local model load) can legitimately take longer, and the chat needs the
/// socket, so wait a while more before giving up with the manual hint.
const READY_WINDOW: Duration = Duration::from_secs(60);
const READY_POLL: Duration = Duration::from_millis(250);

/// Whether `agent` has a `running.lock` naming a live process — the same
/// liveness test [`ensure_running`] uses, exposed so the caller can tell a
/// sealed sandbox from one that will seal on the coming start (#1939).
///
/// The file alone proves nothing: a crashed agent leaves its lock behind
/// (#3071).
pub(super) fn is_running(home: &Path, agent: &str) -> bool {
    let lock = home.join(AGENTS).join(agent).join(RUNNING_LOCK);
    lock_file::classify(&lock).kind == AgentStatusKind::Running
}

/// Ensure `agent` is running. Returns `Ok(true)` once [`is_running`]
/// holds, `Ok(false)` when it could not be confirmed (the caller prints the
/// manual hint), and an error only when `start` itself refused.
pub(super) fn ensure_running(home: &Path, agent: &str) -> Result<bool> {
    if is_running(home, agent) {
        return Ok(true);
    }
    eprintln!("Agent '{agent}' is not running — starting it…");
    crate::cmd::agent::start::cmd_start(agent)?;
    Ok(wait_for(
        || is_running(home, agent),
        READY_WINDOW,
        READY_POLL,
    ))
}

/// Poll until `ready` holds or `window` elapses.
fn wait_for(ready: impl Fn() -> bool, window: Duration, poll: Duration) -> bool {
    let deadline = Instant::now() + window;
    loop {
        if ready() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(poll);
    }
}

/// Lock fixtures for every caller of [`is_running`].
#[cfg(test)]
pub(super) mod test_lock {
    use std::path::Path;

    use mur_common::{LockFile, agent::LockTransports};

    /// Above any pid the supported platforms hand out, so never alive.
    pub const DEAD_PID: u32 = i32::MAX as u32;

    /// Write `agents/<agent>/running.lock` under `home`, naming `pid`.
    pub fn write_lock(home: &Path, agent: &str, pid: u32) {
        let dir = home.join(super::AGENTS).join(agent);
        std::fs::create_dir_all(&dir).unwrap();
        let lock = LockFile {
            schema: 1,
            uuid: "test-uuid".to_string(),
            name: agent.to_string(),
            pid,
            ppid: 1,
            started_at: "2026-01-01T00:00:00Z".to_string(),
            binary_version: "0.0.0".to_string(),
            transports: LockTransports {
                stdio: true,
                unix_socket: None,
                tcp: None,
                webhook: None,
            },
            card_digest: "abc".to_string(),
            capabilities: vec![],
            build_sha: "sha".to_string(),
            proto_version: 1,
            sandbox: None,
            startup_override: None,
            override_rejected: None,
        };
        std::fs::write(
            dir.join(super::RUNNING_LOCK),
            serde_json::to_vec(&lock).unwrap(),
        )
        .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::test_lock::{DEAD_PID, write_lock};
    use super::*;

    /// A slow start has to replace the stale lock before the wait may end.
    #[test]
    fn wait_for_ignores_a_stale_lock_until_a_live_one_replaces_it() {
        let home = tempfile::tempdir().unwrap();
        write_lock(home.path(), "mur", DEAD_PID);
        let ready = || is_running(home.path(), "mur");
        assert!(!wait_for(
            ready,
            Duration::from_millis(50),
            Duration::from_millis(10)
        ));
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                write_lock(home.path(), "mur", std::process::id());
            });
            assert!(wait_for(
                ready,
                Duration::from_secs(5),
                Duration::from_millis(10)
            ));
        });
    }

    #[test]
    fn wait_for_gives_up_after_the_window() {
        assert!(!wait_for(
            || false,
            Duration::from_millis(50),
            Duration::from_millis(10)
        ));
    }

    #[test]
    fn ensure_running_is_a_no_op_when_the_agent_is_alive() {
        let home = tempfile::tempdir().unwrap();
        write_lock(home.path(), "mur", std::process::id());
        assert!(ensure_running(home.path(), "mur").unwrap());
    }

    #[test]
    fn a_lock_left_by_a_dead_process_is_not_running() {
        let home = tempfile::tempdir().unwrap();
        write_lock(home.path(), "mur", DEAD_PID);
        assert!(!is_running(home.path(), "mur"));
    }
}
