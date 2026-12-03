//! Unit tests for `runtime_startup.rs`.
//!
//! Kept out of the helper itself so they compile into exactly one test
//! target: the helper is `#[path]`-included by the lib's unit tests (which
//! the `mur` bin re-compiles) as well as by `skill_install_agent_wire`, and an
//! inline `#[cfg(test)]` module would run three times. Only
//! `skill_install_agent_wire` includes this file.

use std::process::Command;
use std::time::{Duration, Instant};

use crate::runtime_startup::{
    DEFAULT_STARTUP_TIMEOUT, is_ready, parse_startup_timeout, wait_for_runtime,
};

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

/// A runtime that dies during startup (SBPL kill, fail-closed exit) must be
/// reported at once, not after the full ceiling.
#[test]
fn exited_child_fails_fast_instead_of_waiting_out_the_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let lock = dir.path().join("running.lock");
    let sock = dir.path().join("agent.sock");
    let mut child = Command::new("true").spawn().expect("spawn `true`");

    let started = Instant::now();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        wait_for_runtime(&mut child, &lock, &sock);
    }));
    let elapsed = started.elapsed();

    let payload = result.expect_err("an exited runtime must panic");
    let msg = payload
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(msg.contains("exited during startup"), "message: {msg}");
    assert!(
        elapsed < DEFAULT_STARTUP_TIMEOUT / 2,
        "took {elapsed:?}; should fail fast, not wait out the ceiling"
    );
}
