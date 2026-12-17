//! The one rule for whether a bash differential test runs, fails or skips.
//!
//! The differential tests (`printf_tests`, `test_shape_tests`, `tests`) run
//! accepted lines in the `bash` on PATH. Where bash is missing they skip, and
//! libtest swallows a passing test's stderr, so a skip looks exactly like a
//! pass. That is acceptable on a developer machine and never on a job that is
//! meant to prove the classifier against real bash, so there a missing bash
//! fails the test instead.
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
pub(super) const REQUIRE_BASH_ENV: &str = "MUR_TEST_REQUIRE_BASH";

/// Does `bash -c` run and print what it was told to?
fn bash_usable() -> bool {
    Command::new("bash")
        .args(["-c", "echo ok"])
        .output()
        .is_ok_and(|o| o.status.success() && o.stdout.trim_ascii() == b"ok")
}

/// Must this run have a usable bash? See the module note.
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
