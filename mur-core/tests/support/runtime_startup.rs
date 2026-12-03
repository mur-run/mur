//! Shared startup wait for tests that boot a real `mur-agent-runtime`.
//!
//! Included by `#[path]` from both the lib's unit tests
//! (`src/cmd/agent/cli/tests/browser_slash_live_tests.rs`) and the
//! `skill_install_agent_wire` integration test, so the two can never drift
//! apart again. It lives in a subdirectory of `tests/` so Cargo does not
//! auto-discover it as its own integration-test target. Its own unit tests
//! are in `runtime_startup_tests.rs`, included by the integration test only.
//!
//! The timeout is a ceiling, not a sleep: readiness is polled every
//! [`POLL_INTERVAL`] and the wait returns the moment the runtime is up, so a
//! healthy start costs well under a second. The ceiling only decides how long
//! a runtime that never comes up takes to be reported. A fixed 5s ceiling
//! flaked under load (#2695): the socket was already bound and only the
//! `running.lock` write had not landed yet.
//!
//! A runtime that exits during startup is caught by polling the child
//! itself, so a dead runtime fails at once instead of waiting out the
//! ceiling — the ceiling only ever applies to one that is alive but slow.

use std::path::Path;
use std::process::Child;
use std::time::{Duration, Instant};

/// Env var that overrides the startup ceiling, in whole seconds.
pub const STARTUP_TIMEOUT_ENV: &str = "MUR_TEST_RUNTIME_STARTUP_SECS";

/// Ceiling used when [`STARTUP_TIMEOUT_ENV`] is unset or invalid.
pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(15);

const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Parse an override value. Missing, non-numeric or zero falls back to
/// [`DEFAULT_STARTUP_TIMEOUT`] — a zero ceiling would fail every run.
pub fn parse_startup_timeout(raw: Option<&str>) -> Duration {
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
pub fn is_ready(lock: &Path, sock: &Path) -> bool {
    std::fs::metadata(lock).is_ok_and(|m| m.len() > 0) && sock.exists()
}

/// Block until the runtime `child` owning `lock` is up and listening on
/// `sock`. Panics as soon as the child exits before getting there, or with
/// which condition was missing once the ceiling passes.
///
/// Reaping `child` here is safe for the caller's guard: `Child` keeps the
/// exit status, so a later `try_wait` / `wait` / `kill` sees it.
pub fn wait_for_runtime(child: &mut Child, lock: &Path, sock: &Path) {
    let timeout = startup_timeout();
    let deadline = Instant::now() + timeout;
    loop {
        if is_ready(lock, sock) {
            return;
        }
        if let Ok(Some(status)) = child.try_wait() {
            panic!(
                "runtime exited during startup ({status}): running.lock non-empty = {}, \
                 socket {} present = {} (likely killed by the sandbox or a fail-closed \
                 startup check; raising {STARTUP_TIMEOUT_ENV} will not help)",
                std::fs::metadata(lock).is_ok_and(|m| m.len() > 0),
                sock.display(),
                sock.exists(),
            );
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    panic!(
        "runtime did not come up within {}s: running.lock non-empty = {}, socket {} present = {} \
         (still running but slow; on a loaded machine raise {STARTUP_TIMEOUT_ENV})",
        timeout.as_secs(),
        std::fs::metadata(lock).is_ok_and(|m| m.len() > 0),
        sock.display(),
        sock.exists(),
    );
}
