use super::*;
use std::path::PathBuf;

const SCRIPT: &str = "/repo/target/debug/build/foo-1a2b/build-script-build";

fn denied_stderr() -> String {
    format!(
        "error: failed to run custom build command for `foo v0.1.0 (/repo)`\n\n\
         Caused by:\n  could not execute process `{SCRIPT}` (never executed)\n\n\
         Caused by:\n  Operation not permitted (os error 1)\n"
    )
}

#[test]
fn recognises_exit_101_exec_denial_and_names_the_program() {
    let hit = cargo_exec_denial(Some(101), &denied_stderr()).expect("denial");
    assert_eq!(hit.blocked.as_deref(), Some(SCRIPT));
}

#[test]
fn same_text_under_another_exit_code_is_not_a_cargo_denial() {
    assert_eq!(cargo_exec_denial(Some(126), &denied_stderr()), None);
    assert_eq!(cargo_exec_denial(None, &denied_stderr()), None);
}

#[test]
fn an_ordinary_compile_error_is_not_a_denial() {
    let stderr = "error[E0425]: cannot find value `x` in this scope\n";
    assert_eq!(cargo_exec_denial(Some(101), stderr), None);
}

#[test]
fn a_crash_after_start_is_not_a_denial() {
    // Ran, then failed: no "(never executed)" marker.
    let stderr = denied_stderr().replace(" (never executed)", "");
    assert_eq!(cargo_exec_denial(Some(101), &stderr), None);
}

#[test]
fn a_report_without_a_program_still_matches() {
    let stderr = "(never executed)\nOperation not permitted (os error 1)\n";
    let hit = cargo_exec_denial(Some(101), stderr).expect("denial");
    assert_eq!(hit.blocked, None);
    assert!(cargo_denial_hint(&hit, None).contains("a build program"));
}

#[test]
fn hint_for_no_lane_names_the_grant() {
    let hit = cargo_exec_denial(Some(101), &denied_stderr()).unwrap();
    let grant = PathBuf::from("/repo/target");
    let hint = cargo_denial_hint(&hit, Some(&BuildLane::NoLane { grant }));
    assert!(hint.contains(SCRIPT), "{hint}");
    assert!(hint.contains("/repo/target"), "{hint}");
    assert!(hint.contains("processes.spawn.allowed_dirs"), "{hint}");
}

#[test]
fn hint_for_default_or_unknown_lane_points_at_allowed_dirs() {
    let hit = cargo_exec_denial(Some(101), &denied_stderr()).unwrap();
    for lane in [Some(&BuildLane::Default), None] {
        let hint = cargo_denial_hint(&hit, lane);
        assert!(hint.starts_with("[cargo: the sandbox refused"), "{hint}");
        assert!(hint.contains("processes.spawn.allowed_dirs"), "{hint}");
    }
}
