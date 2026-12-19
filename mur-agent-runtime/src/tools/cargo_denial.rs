//! Cargo's report of a sandbox exec denial, recognised and explained (sealed
//! build-lane routing §3.6, #2784).
//!
//! A build script or proc-macro the seal refuses to execute does not surface
//! as bash's exit 126: cargo catches the failed `execve` and exits 101 with
//!
//! ```text
//! error: failed to run custom build command for `foo v0.1.0 (/repo)`
//!
//! Caused by:
//!   could not execute process `/repo/target/debug/build/foo-1a2b/build-script-build` (never executed)
//!
//! Caused by:
//!   Operation not permitted (os error 1)
//! ```
//!
//! which reads like a bug in the crate, not a sandbox boundary. Kept apart from
//! `denial.rs`, which sits at the 800-line limit.

use mur_track::turn::lane::BuildLane;

/// Cargo's exit code for a failed build.
const CARGO_FAILURE_EXIT: i32 = 101;
/// The line cargo prints when `execve` itself failed.
const COULD_NOT_EXECUTE: &str = "could not execute process";
/// Cargo's marker that the process never started (a spawn error, not a crash).
const NEVER_EXECUTED: &str = "(never executed)";
/// The kernel's refusal, as the OS error text.
const NOT_PERMITTED: &str = "Operation not permitted";

/// A cargo build that failed because the sandbox refused an `execve`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CargoExecDenial {
    /// The program cargo tried to run, when the report names one.
    pub blocked: Option<String>,
}

/// Recognise the cargo exit-101 shape of an exec denial. Exit 101 with any
/// other stderr (a compile error, a failing test) is not this, and neither is
/// the same text under another exit code.
pub(crate) fn cargo_exec_denial(exit_code: Option<i32>, stderr: &str) -> Option<CargoExecDenial> {
    if exit_code != Some(CARGO_FAILURE_EXIT)
        || !stderr.contains(NEVER_EXECUTED)
        || !stderr.contains(NOT_PERMITTED)
    {
        return None;
    }
    // The program sits in backticks right after the marker phrase.
    let blocked = stderr
        .split(COULD_NOT_EXECUTE)
        .nth(1)
        .and_then(|after| after.split('`').nth(1))
        .and_then(|cmd| cmd.split_whitespace().next())
        .map(str::to_string);
    Some(CargoExecDenial { blocked })
}

/// The note that replaces "could not execute process" with what it means.
/// `lane` is where routing would build, when the caller could work it out. The
/// advice never suggests widening the sandbox from inside it.
pub(crate) fn cargo_denial_hint(denial: &CargoExecDenial, lane: Option<&BuildLane>) -> String {
    let what = match &denial.blocked {
        Some(p) => format!("the sandbox refused to run {p}"),
        None => "the sandbox refused to run a build program".to_string(),
    };
    let next = match lane {
        Some(BuildLane::Routed { lane, .. }) => format!(
            "Build in this checkout's lane instead: CARGO_TARGET_DIR={}",
            lane.dir().display()
        ),
        Some(BuildLane::NoLane { grant }) => format!(
            "This checkout has no build lane: add {} to processes.spawn.allowed_dirs and \
             restart the agent",
            grant.display()
        ),
        Some(BuildLane::Default) | None => "Build output must sit under a directory the \
             sandbox let this agent execute from when it started \
             (processes.spawn.allowed_dirs)"
            .to_string(),
    };
    format!("[cargo: {what}. {next}.]")
}

#[cfg(test)]
#[path = "cargo_denial_tests.rs"]
mod tests;
