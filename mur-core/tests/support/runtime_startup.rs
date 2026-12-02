//! Shared startup wait for tests that boot a real `mur-agent-runtime`.
//!
//! Included by `#[path]` from both the lib's unit tests
//! (`src/cmd/agent/cli/tests/browser_slash_live_tests.rs`) and the
//! `skill_install_agent_wire` integration test, so the two can never drift
//! apart again. It lives in a subdirectory of `tests/` so Cargo does not
//! auto-discover it as its own integration-test target.
//!
//! The timeout is a ceiling, not a sleep: readiness is polled every
//! [`POLL_INTERVAL`] and the wait returns the moment the runtime is up, so a
//! healthy start costs well under a second. The ceiling only decides how long
//! a runtime that never comes up takes to be reported. A fixed 5s ceiling
//! flaked under load (#2695): the socket was already bound and only the
//! `running.lock` write had not landed yet.

use std::path::Path;
use std::time::{Duration, Instant};

/// Env var that overrides the startup ceiling, in whole seconds.
pub const STARTUP_TIMEOUT_ENV: &str = "MUR_TEST_RUNTIME_STARTUP_SECS";

/// Ceiling used when [`STARTUP_TIMEOUT_ENV`] is unset or invalid.
pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(15);

const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Parse an override value. Missing, non-numeric or zero falls back to
/// [`DEFAULT_STARTUP_TIMEOUT`] — a zero ceiling would fail every run.
fn parse_startup_timeout(raw: Option<&str>) -> Duration {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_STARTUP_TIMEOUT)
}

fn startup_timeout() -> Duration {
    parse_startup_timeout(std::env::var(STARTUP_TIMEOUT_ENV).ok().as_deref())
}

/// Both conditions are waited for rather than assumed:
///
/// - `running.lock` non-empty — the runtime came up at all. The macOS SBPL
///   sandbox may kill it mid-startup, and a zero-byte lock is that signal.
/// - the socket exists — it is actually reachable, not just started.
fn is_ready(lock: &Path, sock: &Path) -> bool {
    std::fs::metadata(lock).is_ok_and(|m| m.len() > 0) && sock.exists()
}

/// Block until the runtime owning `lock` is up and listening on `sock`, or
/// panic with which condition was missing once the ceiling passes.
pub fn wait_for_runtime(lock: &Path, sock: &Path) {
    let timeout = startup_timeout();
    let deadline = Instant::now() + timeout;
    loop {
        if is_ready(lock, sock) {
            return;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    panic!(
        "runtime did not come up within {}s: running.lock non-empty = {}, socket {} present = {} \
         (sandbox may have killed it mid-startup; on a loaded machine raise {STARTUP_TIMEOUT_ENV})",
        timeout.as_secs(),
        std::fs::metadata(lock).is_ok_and(|m| m.len() > 0),
        sock.display(),
        sock.exists(),
    );
}

#[cfg(test)]
mod runtime_startup_tests {
    use super::*;

    #[test]
    fn unset_override_uses_default() {
        assert_eq!(parse_startup_timeout(None), DEFAULT_STARTUP_TIMEOUT);
    }

    #[test]
    fn numeric_override_is_seconds() {
        assert_eq!(parse_startup_timeout(Some(" 40 ")), Duration::from_secs(40));
    }

    #[test]
    fn zero_or_garbage_override_falls_back() {
        assert_eq!(parse_startup_timeout(Some("0")), DEFAULT_STARTUP_TIMEOUT);
        assert_eq!(parse_startup_timeout(Some("soon")), DEFAULT_STARTUP_TIMEOUT);
    }

    #[test]
    fn ready_needs_both_nonempty_lock_and_socket() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("running.lock");
        let sock = dir.path().join("agent.sock");
        assert!(!is_ready(&lock, &sock));
        std::fs::write(&sock, b"").unwrap();
        std::fs::write(&lock, b"").unwrap();
        assert!(!is_ready(&lock, &sock), "zero-byte lock is not ready");
        std::fs::write(&lock, b"123").unwrap();
        assert!(is_ready(&lock, &sock));
    }
}
