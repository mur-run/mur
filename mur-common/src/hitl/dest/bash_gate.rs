//! The one rule for whether a bash differential test runs, fails or skips.
//!
//! The differential tests (`printf_tests`, `test_shape_tests`, `tests`) run
//! accepted lines in the `bash` on PATH. Where bash is missing they skip.
//! An early `return` would report the skip as a pass (libtest swallows a
//! passing test's stderr), so the skip is made visible at build time instead:
//! `mur-common/build.rs` probes the same `bash -c 'echo ok'` and, when bash
//! is unusable and not required, sets `cfg(mur_no_bash)`. Each differential
//! carries `#[cfg_attr(mur_no_bash, ignore = ...)]`, so the run reports it as
//! ignored, not passed.
//!
//! `bash_or_skip()` below stays as the runtime backstop: if the build-time
//! probe is stale (bash removed after the build), a required run still fails
//! and an optional one still returns early.
//!
//! A skip is acceptable on a developer machine and never on a job that is
//! meant to prove the classifier against real bash, so there a missing bash
//! fails the test instead, and `build.rs` never sets the cfg.
//!
//! Bash is required when either holds:
//!  - `MUR_TEST_REQUIRE_BASH=1` is set and the target is not Windows. CI's
//!    `Test (ubuntu-24.04)` and `Test (macos-15)` jobs set it on the
//!    workspace nextest step (`.github/workflows/ci.yml`), next to
//!    `MUR_TEST_REQUIRE_SSH` / `MUR_TEST_REQUIRE_LOGIN`.
//!  - `CI` is set and the target is not Windows, so another CI that forgets
//!    the variable still cannot skip on Unix.
//!
//! Windows is exempt: the `bash` found first there can be the WSL launcher,
//! which exits at once, and how bash counts arguments is a property of bash,
//! not of the OS. A Windows run with a usable bash still runs every
//! differential.

use std::process::Command;

/// Env var that turns a skipped bash differential into a failure.
/// `mur-common/build.rs` repeats this name; keep the two in step.
pub(super) const REQUIRE_BASH_ENV: &str = "MUR_TEST_REQUIRE_BASH";

/// Does `bash -c` run and print what it was told to? `build.rs` runs the
/// same probe to decide `cfg(mur_no_bash)`.
fn bash_usable() -> bool {
    Command::new("bash")
        .args(["-c", "echo ok"])
        .output()
        .is_ok_and(|o| o.status.success() && o.stdout.trim_ascii() == b"ok")
}

/// Must this run have a usable bash? See the module note. `build.rs` applies
/// the same rule, so it never marks a required run's tests ignored.
fn bash_required() -> bool {
    if cfg!(windows) {
        return false;
    }
    std::env::var_os("CI").is_some() || std::env::var(REQUIRE_BASH_ENV).is_ok_and(|v| v == "1")
}

/// `true` when the differential named `what` should run. Panics when bash is
/// unusable on a run that requires it; otherwise reports the skip and
/// returns `false`, and the caller returns early.
pub(super) fn bash_or_skip(what: &str) -> bool {
    if bash_usable() {
        return true;
    }
    assert!(
        !bash_required(),
        "bash is required for {what} here ({REQUIRE_BASH_ENV}=1 or CI is set), \
         but no usable bash is on PATH"
    );
    eprintln!("skipped: no usable bash, {what} did not run");
    false
}
