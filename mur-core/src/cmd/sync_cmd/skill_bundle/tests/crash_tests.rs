//! Spec §8 "Crash recovery" rows (kill, not power loss).

use super::super::{MANIFEST_FILE, RealFs, TEMP_TAG};
use super::install_tests::run;
use super::support::*;

fn sd(t: &tempfile::TempDir) -> std::path::PathBuf {
    t.path().join("skills/s")
}

fn temp_files(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(TEMP_TAG))
        .collect()
}

/// (a) Killed after step 4, before step 5.
#[test]
fn kill_before_m1_leaves_unlisted_conflicts_and_next_run_still_removes_stale() {
    let t = tempfile::tempdir().unwrap();
    run(&RealFs, &t, "s", &[entry("scripts/stale.sh", b"s")]);
    let fs = FaultFs::new().on(Op::WriteNew, MANIFEST_FILE, 1, Action::Kill);
    expect_kill(|| run(&fs, &t, "s", &[entry("scripts/new.sh", b"n")]));
    let d = sd(&t);
    assert_eq!(
        manifest_lines(&d).unwrap(),
        ["scripts/stale.sh"],
        "manifest unchanged"
    );
    assert_eq!(read_string(&d.join("scripts/new.sh")), "n");
    run(&RealFs, &t, "s", &[entry("scripts/new.sh", b"n")]);
    assert!(
        !d.join("scripts/stale.sh").exists(),
        "stale file still removed"
    );
    assert_eq!(
        read_string(&d.join("scripts/new.sh")),
        "n",
        "conflict left byte-identical"
    );
    assert!(manifest_lines(&d).is_none(), "conflict never listed");
}

/// (a2) Killed in the middle of step 4 with several entries.
#[test]
fn kill_mid_step_4_yields_three_handled_states() {
    let t = tempfile::tempdir().unwrap();
    let e = [
        entry("scripts/a.sh", b"a"),
        entry("scripts/b.sh", b"b"),
        entry("scripts/c.sh", b"c"),
    ];
    let fs = FaultFs::new().on(Op::Rename, "scripts/b.sh", 1, Action::Kill);
    expect_kill(|| run(&fs, &t, "s", &e));
    let scripts = sd(&t).join("scripts");
    assert!(scripts.join("a.sh").exists(), "completed");
    assert!(
        !scripts.join("b.sh").exists() && !scripts.join("c.sh").exists(),
        "not yet written"
    );
    let leftovers = temp_files(&scripts);
    assert_eq!(leftovers.len(), 1, "one .mur-tmp- leftover");
    run(&RealFs, &t, "s", &e);
    assert_eq!(
        manifest_lines(&sd(&t)).unwrap(),
        ["scripts/b.sh", "scripts/c.sh"],
        "a.sh is a conflict"
    );
    assert_eq!(
        temp_files(&scripts),
        leftovers,
        "leftover ignored, never listed or removed"
    );
}

/// (b) Killed after step 5, before step 6.
#[test]
fn kill_after_m1_before_removal_then_next_run_removes_stale() {
    let t = tempfile::tempdir().unwrap();
    run(
        &RealFs,
        &t,
        "s",
        &[entry("scripts/stale.sh", b"s"), entry("scripts/a.sh", b"a")],
    );
    let fs = FaultFs::new().on(Op::RemoveFile, "scripts/stale.sh", 1, Action::Kill);
    expect_kill(|| run(&fs, &t, "s", &[entry("scripts/a.sh", b"a")]));
    assert!(sd(&t).join("scripts/stale.sh").exists());
    run(&RealFs, &t, "s", &[entry("scripts/a.sh", b"a")]);
    assert!(!sd(&t).join("scripts/stale.sh").exists());
    assert_eq!(manifest_lines(&sd(&t)).unwrap(), ["scripts/a.sh"]);
}

/// (c) Killed after step 6, before step 8.
#[test]
fn kill_before_final_manifest_then_next_run_rewrites_it() {
    let t = tempfile::tempdir().unwrap();
    run(
        &RealFs,
        &t,
        "s",
        &[entry("scripts/stale.sh", b"s"), entry("scripts/a.sh", b"a")],
    );
    let fs = FaultFs::new().on(Op::WriteNew, MANIFEST_FILE, 2, Action::Kill);
    expect_kill(|| run(&fs, &t, "s", &[entry("scripts/a.sh", b"a")]));
    assert_eq!(
        manifest_lines(&sd(&t)).unwrap(),
        ["scripts/a.sh", "scripts/stale.sh"],
        "M1 lists a removed path"
    );
    assert!(!sd(&t).join("scripts/stale.sh").exists());
    run(&RealFs, &t, "s", &[entry("scripts/a.sh", b"a")]);
    assert_eq!(manifest_lines(&sd(&t)).unwrap(), ["scripts/a.sh"]);
}

/// A table path not written before the kill, then created by the user.
#[test]
fn unconfirmed_path_is_never_listed_or_deleted() {
    let t = tempfile::tempdir().unwrap();
    let e = [entry("scripts/a.sh", b"a"), entry("scripts/b.sh", b"b")];
    let fs = FaultFs::new().on(Op::WriteNew, "b.sh", 1, Action::Kill);
    expect_kill(|| run(&fs, &t, "s", &e));
    write(&sd(&t).join("scripts/b.sh"), "user");
    run(&RealFs, &t, "s", &e);
    assert_eq!(read_string(&sd(&t).join("scripts/b.sh")), "user");
    assert!(
        !manifest_lines(&sd(&t))
            .unwrap_or_default()
            .contains(&"scripts/b.sh".to_string())
    );
    run(&RealFs, &t, "s", &[]); // a later release drops both paths
    assert_eq!(read_string(&sd(&t).join("scripts/b.sh")), "user");
}
