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
    let (kept, _) = e.split_once("\n…[truncated").expect("cut marker");
    assert_eq!(kept, "研".repeat(DEP_OUTPUT_EXCERPT_MAX_CHARS));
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
            for text in [&a, &b] {
                let spill = &spill;
                sc.spawn(move || {
                    let e = dep_output_excerpt("plan", text, Some(spill));
                    assert!(e.contains("full output: "), "a writer failed: {e}");
                });
            }
        }
    });
    let got = std::fs::read_to_string(dir.path().join("dep-outputs/plan.md")).unwrap();
    assert!(got == a || got == b, "spill file is a mix of two writers");
}

/// The spill lands under the run owner's shared dir when one is named, and
/// under the control plane's otherwise — resolved without touching the
/// process environment, so this is safe under parallel tests.
#[test]
fn the_spill_dir_is_owned_by_the_run_owner_or_the_control_plane() {
    let home = tempfile::tempdir().unwrap();
    let shared = |agent: &str| {
        mur_common::paths::agent_shared_dir(home.path(), agent)
            .join("fleet-m-01a2")
            .join("dep-outputs")
    };
    let s = "x".repeat(DEP_OUTPUT_EXCERPT_MAX_CHARS + 1);

    let owned = DepSpill::for_run_as(home.path(), "fleet-m-01a2", Some("reviewer")).unwrap();
    let e = dep_output_excerpt("plan", &s, Some(&owned));
    let path = shared("reviewer").join("plan.md");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), s);
    assert!(e.contains(&path.display().to_string()), "{e}");

    let fallback = DepSpill::for_run_as(home.path(), "fleet-m-01a2", None).unwrap();
    dep_output_excerpt("plan", &s, Some(&fallback));
    let cp = crate::channel_writer::CONTROL_PLANE_AGENT;
    assert!(shared(cp).join("plan.md").is_file());
}

/// When the spill directory itself cannot be created, the marker reports
/// the failure and names no path.
#[test]
fn a_spill_dir_that_cannot_be_created_is_reported_not_named() {
    let dir = tempfile::tempdir().unwrap();
    // A regular file where a parent directory must go: create_dir_all fails.
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, "not a dir").unwrap();
    let spill_dir = blocker.join("dep-outputs");
    let spill = DepSpill::at(spill_dir.clone());
    let s = "x".repeat(DEP_OUTPUT_EXCERPT_MAX_CHARS + 1);
    let e = dep_output_excerpt("plan", &s, Some(&spill));
    assert!(e.contains("full output could not be saved"), "{e}");
    assert!(!e.contains(&spill_dir.display().to_string()), "{e}");
    assert!(!spill_dir.exists());
}

/// A 4-byte char straddling the cut: the excerpt keeps exactly the first
/// MAX chars, char for char, and never splits the surrogate-sized char.
#[test]
fn the_cut_lands_exactly_on_a_char_boundary_next_to_a_4_byte_char() {
    let head = format!("{}😀", "a".repeat(DEP_OUTPUT_EXCERPT_MAX_CHARS - 1));
    let s = format!("{head}😀tail");
    let e = dep_output_excerpt("plan", &s, None);
    let (kept, marker) = e.split_once("\n…[truncated").expect("cut marker");
    assert_eq!(kept, head);
    assert_eq!(kept.chars().count(), DEP_OUTPUT_EXCERPT_MAX_CHARS);
    assert!(marker.contains(&format!(
        "showing {DEP_OUTPUT_EXCERPT_MAX_CHARS} of {} chars",
        DEP_OUTPUT_EXCERPT_MAX_CHARS + 5
    )));
}
