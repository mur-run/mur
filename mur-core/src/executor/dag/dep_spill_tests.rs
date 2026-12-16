use super::*;

#[test]
fn dep_output_excerpt_counts_chars_not_bytes() {
    // 3 bytes per char: a byte cap would have cut this at a third.
    let fits = "研".repeat(DEP_OUTPUT_EXCERPT_MAX_CHARS);
    assert_eq!(dep_output_excerpt("plan", &fits, None), fits);
    assert_eq!(dep_output_excerpt("plan", "ok", None), "ok");
}

#[test]
fn dep_output_excerpt_without_spill_says_nothing_was_saved() {
    let s = "研".repeat(DEP_OUTPUT_EXCERPT_MAX_CHARS + 5);
    let e = dep_output_excerpt("plan", &s, None);
    assert!(e.starts_with(&"研".repeat(DEP_OUTPUT_EXCERPT_MAX_CHARS)));
    assert!(e.contains(&format!(
        "showing {DEP_OUTPUT_EXCERPT_MAX_CHARS} of {} chars",
        DEP_OUTPUT_EXCERPT_MAX_CHARS + 5
    )));
    assert!(e.contains("full output not saved"));
}

/// The 2026-12-16 marketing run: reviewers got a cut plan and nowhere to
/// read the rest. Over the cap, the whole text must land on disk and the
/// marker must name that file.
#[test]
fn an_over_cap_output_is_spilled_whole_and_the_marker_names_it() {
    let dir = tempfile::tempdir().unwrap();
    let spill = DepSpill::at(dir.path().join("dep-outputs"));
    let s = format!("{}TAIL", "x".repeat(DEP_OUTPUT_EXCERPT_MAX_CHARS));
    let e = dep_output_excerpt("plan-2", &s, Some(&spill));
    let path = dir.path().join("dep-outputs").join("plan-2.md");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), s);
    assert!(e.contains(&format!("full output: {}", path.display())));
    assert!(!e.contains("TAIL\n"), "the excerpt itself stays capped");
}

#[test]
fn a_hostile_step_id_is_never_joined_into_the_spill_path() {
    let dir = tempfile::tempdir().unwrap();
    let spill = DepSpill::at(dir.path().join("dep-outputs"));
    let s = "x".repeat(DEP_OUTPUT_EXCERPT_MAX_CHARS + 1);
    let e = dep_output_excerpt("../escape", &s, Some(&spill));
    assert!(e.contains("full output could not be saved"));
    assert!(!dir.path().join("escape.md").exists());
}

#[test]
fn a_run_without_run_id_has_no_spill_dir() {
    let home = tempfile::tempdir().unwrap();
    assert!(DepSpill::for_run(home.path(), "").is_none());
    assert!(DepSpill::for_run(home.path(), "../x").is_none());
    assert!(DepSpill::for_run(home.path(), "fleet-m-01a2").is_some());
}

#[test]
fn the_no_spill_marker_covers_an_invalid_run_id_too() {
    let s = "x".repeat(DEP_OUTPUT_EXCERPT_MAX_CHARS + 1);
    let e = dep_output_excerpt("plan", &s, None);
    assert!(e.contains("missing or invalid run_id"), "{e}");
}

/// A failed rename must not leave a temp file behind, and the marker must
/// not name a path that was never written.
#[test]
fn a_failed_spill_cleans_its_temp_file_and_names_no_path() {
    let dir = tempfile::tempdir().unwrap();
    let spill_dir = dir.path().join("dep-outputs");
    // A directory where the spill file should go makes the rename fail.
    std::fs::create_dir_all(spill_dir.join("plan.md").join("occupied")).unwrap();
    let spill = DepSpill::at(spill_dir.clone());
    let s = "x".repeat(DEP_OUTPUT_EXCERPT_MAX_CHARS + 1);
    let e = dep_output_excerpt("plan", &s, Some(&spill));
    assert!(e.contains("full output could not be saved"), "{e}");
    assert!(!e.contains(&spill_dir.join("plan.md").display().to_string()));
    let leftovers: Vec<_> = std::fs::read_dir(&spill_dir)
        .unwrap()
        .map(|d| d.unwrap().file_name())
        .filter(|n| n.to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "temp files left behind: {leftovers:?}"
    );
}

/// Two writers spilling the same step must not share a temp file: each
/// finishes with a complete file, never an interleaved one.
#[test]
fn concurrent_spills_of_one_step_never_interleave() {
    let dir = tempfile::tempdir().unwrap();
    let spill = DepSpill::at(dir.path().join("dep-outputs"));
    let a = "a".repeat(DEP_OUTPUT_EXCERPT_MAX_CHARS * 4);
    let b = "b".repeat(DEP_OUTPUT_EXCERPT_MAX_CHARS * 4);
    std::thread::scope(|sc| {
        for _ in 0..8 {
            sc.spawn(|| dep_output_excerpt("plan", &a, Some(&spill)));
            sc.spawn(|| dep_output_excerpt("plan", &b, Some(&spill)));
        }
    });
    let got = std::fs::read_to_string(dir.path().join("dep-outputs/plan.md")).unwrap();
    assert!(got == a || got == b, "spill file is a mix of two writers");
}
