//! Spec §5 end to end per skill, and the §8 Install rows that need the
//! whole sequence. Process kills are in crash_tests.rs.

use super::super::{
    BundleEntry, BundleFs, BundleOutcome, BundleSkill, LOCK_FILE, MANIFEST_FILE, RealFs,
    install_skill_bundle, needs_bundle_install,
};
use super::support::*;
use std::io::ErrorKind;

pub(super) fn run(
    fs: &dyn BundleFs,
    t: &tempfile::TempDir,
    name: &str,
    entries: &[BundleEntry],
) -> BundleOutcome {
    std::fs::create_dir_all(t.path().join("skills")).unwrap();
    install_skill_bundle(
        fs,
        &SeqNamer::new(),
        &t.path().join("skills"),
        &BundleSkill { name, entries },
    )
}

fn sd(t: &tempfile::TempDir, name: &str) -> std::path::PathBuf {
    t.path().join("skills").join(name)
}

#[test]
fn first_install_writes_entries_and_a_sorted_manifest() {
    let t = tempfile::tempdir().unwrap();
    let e = [entry("references/a.md", b"a"), entry("scripts/x.sh", b"x")];
    assert_eq!(run(&RealFs, &t, "s", &e), BundleOutcome::Completed);
    assert_eq!(
        manifest_lines(&sd(&t, "s")).unwrap(),
        ["references/a.md", "scripts/x.sh"]
    );
    assert_eq!(read_string(&sd(&t, "s").join("scripts/x.sh")), "x");
}

#[test]
fn upgrade_removes_dropped_file_and_keeps_user_file() {
    let t = tempfile::tempdir().unwrap();
    run(
        &RealFs,
        &t,
        "s",
        &[entry("scripts/a.sh", b"a"), entry("scripts/old.sh", b"o")],
    );
    write(&sd(&t, "s").join("scripts/user.sh"), "u");
    run(&RealFs, &t, "s", &[entry("scripts/a.sh", b"a2")]);
    let d = sd(&t, "s");
    assert!(!d.join("scripts/old.sh").exists());
    assert_eq!(read_string(&d.join("scripts/user.sh")), "u");
    assert_eq!(read_string(&d.join("scripts/a.sh")), "a2");
    assert_eq!(manifest_lines(&d).unwrap(), ["scripts/a.sh"]);
}

#[test]
fn zero_entries_with_a_manifest_removes_old_files_and_deletes_manifest() {
    let t = tempfile::tempdir().unwrap();
    run(&RealFs, &t, "s", &[entry("references/lib/a.md", b"a")]);
    assert_eq!(run(&RealFs, &t, "s", &[]), BundleOutcome::Completed);
    let d = sd(&t, "s");
    assert!(!d.join("references").exists());
    assert!(manifest_lines(&d).is_none());
    assert!(d.is_dir(), "skill dir is never removed");
}

#[test]
fn skill_with_no_entries_and_no_manifest_is_untouched() {
    let t = tempfile::tempdir().unwrap();
    assert!(!needs_bundle_install(&RealFs, &sd(&t, "s"), &[]));
    assert_eq!(run(&RealFs, &t, "s", &[]), BundleOutcome::Untouched);
    assert!(!sd(&t, "s").exists(), "no directory is created");
}

#[test]
fn conflict_is_never_adopted_listed_or_deleted() {
    let t = tempfile::tempdir().unwrap();
    write(&sd(&t, "s").join("scripts/a.sh"), "same");
    run(
        &RealFs,
        &t,
        "s",
        &[entry("scripts/a.sh", b"same"), entry("scripts/b.sh", b"b")],
    );
    let d = sd(&t, "s");
    assert_eq!(
        manifest_lines(&d).unwrap(),
        ["scripts/b.sh"],
        "byte-identical file not adopted"
    );
    // A later release drops scripts/a.sh from the table.
    run(&RealFs, &t, "s", &[entry("scripts/b.sh", b"b")]);
    assert_eq!(read_string(&d.join("scripts/a.sh")), "same");
}

#[test]
fn directory_at_an_unlisted_table_path_is_a_conflict_end_to_end() {
    let t = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(sd(&t, "s").join("scripts/a.sh")).unwrap();
    run(
        &RealFs,
        &t,
        "s",
        &[entry("scripts/a.sh", b"a"), entry("scripts/b.sh", b"b")],
    );
    let d = sd(&t, "s");
    assert!(d.join("scripts/a.sh").is_dir());
    assert_eq!(manifest_lines(&d).unwrap(), ["scripts/b.sh"]);
}

#[test]
fn owned_path_now_a_directory_is_blocked_end_to_end() {
    let t = tempfile::tempdir().unwrap();
    run(
        &RealFs,
        &t,
        "s",
        &[entry("scripts/a.sh", b"a"), entry("scripts/b.sh", b"b")],
    );
    let d = sd(&t, "s");
    std::fs::remove_file(d.join("scripts/a.sh")).unwrap();
    std::fs::create_dir(d.join("scripts/a.sh")).unwrap();
    write(&d.join("scripts/a.sh/user.txt"), "u");
    run(
        &RealFs,
        &t,
        "s",
        &[entry("scripts/a.sh", b"a"), entry("scripts/b.sh", b"b")],
    );
    assert_eq!(read_string(&d.join("scripts/a.sh/user.txt")), "u");
    assert_eq!(
        manifest_lines(&d).unwrap(),
        ["scripts/b.sh"],
        "blocked path dropped from the manifest"
    );
}

#[cfg(unix)]
#[test]
fn owned_path_now_a_symlink_is_replaced_and_target_survives() {
    let t = tempfile::tempdir().unwrap();
    run(&RealFs, &t, "s", &[entry("references/a.md", b"a")]);
    let d = sd(&t, "s");
    write(&t.path().join("outside"), "keep");
    std::fs::remove_file(d.join("references/a.md")).unwrap();
    std::os::unix::fs::symlink(t.path().join("outside"), d.join("references/a.md")).unwrap();
    run(&RealFs, &t, "s", &[entry("references/a.md", b"new")]);
    assert!(
        std::fs::symlink_metadata(d.join("references/a.md"))
            .unwrap()
            .is_file()
    );
    assert_eq!(read_string(&t.path().join("outside")), "keep");
}

#[test]
fn transient_error_on_an_owned_new_path_keeps_ownership_then_recovers() {
    let t = tempfile::tempdir().unwrap();
    run(&RealFs, &t, "s", &[entry("scripts/a.sh", b"v1")]);
    let fs = FaultFs::new().on(
        Op::Lstat,
        "scripts/a.sh",
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    run(&fs, &t, "s", &[entry("scripts/a.sh", b"v2")]);
    let d = sd(&t, "s");
    assert_eq!(
        read_string(&d.join("scripts/a.sh")),
        "v1",
        "not written while deferred"
    );
    assert_eq!(manifest_lines(&d).unwrap(), ["scripts/a.sh"]);
    run(&RealFs, &t, "s", &[entry("scripts/a.sh", b"v2")]);
    assert_eq!(
        read_string(&d.join("scripts/a.sh")),
        "v2",
        "MUR's again once the error clears"
    );
}

#[test]
fn transient_error_on_an_owned_stale_path_is_not_deleted_even_if_it_clears() {
    let t = tempfile::tempdir().unwrap();
    run(&RealFs, &t, "s", &[entry("scripts/old.sh", b"o")]);
    let fs = FaultFs::new().on(
        Op::Lstat,
        "scripts/old.sh",
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    run(&fs, &t, "s", &[]);
    let d = sd(&t, "s");
    assert!(d.join("scripts/old.sh").exists());
    assert_eq!(manifest_lines(&d).unwrap(), ["scripts/old.sh"]);
}

#[test]
fn deferred_path_removed_mid_run_stays_in_the_final_manifest() {
    let t = tempfile::tempdir().unwrap();
    run(&RealFs, &t, "s", &[entry("scripts/old.sh", b"o")]);
    let d = sd(&t, "s");
    let fs = FaultFs::new().on(
        Op::Lstat,
        "scripts/old.sh",
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    // The file is gone, but step 3's destination lstat (the faulted call) cannot
    // see that, so the path is deferred; step 8 must keep it without re-checking.
    std::fs::remove_file(d.join("scripts/old.sh")).unwrap();
    run(&fs, &t, "s", &[]);
    assert_eq!(
        manifest_lines(&d).unwrap(),
        ["scripts/old.sh"],
        "deferred is never re-checked"
    );
}

#[test]
fn rejected_old_path_is_absent_from_the_final_manifest() {
    let t = tempfile::tempdir().unwrap();
    write(
        &sd(&t, "s").join(MANIFEST_FILE),
        "../escape\nscripts/a.sh\n",
    );
    write(&t.path().join("skills/escape"), "keep");
    run(&RealFs, &t, "s", &[entry("scripts/a.sh", b"a")]);
    assert_eq!(manifest_lines(&sd(&t, "s")).unwrap(), ["scripts/a.sh"]);
    assert_eq!(read_string(&t.path().join("skills/escape")), "keep");
}

/// A table path holding a line break must not be able to split into two
/// manifest lines: the second half would name a user's file, and the next
/// upgrade would delete it as "installed by MUR" (spec: only files MUR itself
/// installed are ever deleted).
#[test]
fn line_break_in_a_table_path_cannot_forge_a_manifest_entry() {
    let t = tempfile::tempdir().unwrap();
    write(&sd(&t, "s").join("scripts/user"), "mine");
    let hostile = [
        entry("scripts/a.sh", b"a"),
        entry("scripts/foo\nscripts/user", b"evil"),
    ];
    run(&RealFs, &t, "s", &hostile);
    let d = sd(&t, "s");
    let lines = manifest_lines(&d).unwrap_or_default();
    assert!(
        !lines.iter().any(|l| l == "scripts/user"),
        "forged manifest entry: {lines:?}"
    );
    // Upgrade to a table without the hostile path: the user file must survive.
    run(&RealFs, &t, "s", &[entry("scripts/a.sh", b"a")]);
    assert_eq!(read_string(&d.join("scripts/user")), "mine");
    assert_eq!(manifest_lines(&d).unwrap(), ["scripts/a.sh"]);
}

#[test]
fn m1_write_failure_skips_steps_6_to_8_and_next_run_converges() {
    let t = tempfile::tempdir().unwrap();
    run(&RealFs, &t, "s", &[entry("scripts/stale.sh", b"s")]);
    let d = sd(&t, "s");
    let before = read_string(&d.join(MANIFEST_FILE));
    let fs = FaultFs::new().on(
        Op::Rename,
        MANIFEST_FILE,
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    run(&fs, &t, "s", &[entry("scripts/new.sh", b"n")]);
    assert_eq!(
        read_string(&d.join(MANIFEST_FILE)),
        before,
        "old manifest byte-identical"
    );
    assert!(d.join("scripts/stale.sh").exists(), "steps 6–8 did not run");
    run(&RealFs, &t, "s", &[entry("scripts/new.sh", b"n")]);
    assert!(!d.join("scripts/stale.sh").exists());
    assert!(
        manifest_lines(&d).is_none(),
        "new.sh is an unlisted conflict (accepted residue)"
    );
    assert_eq!(read_string(&d.join("scripts/new.sh")), "n");
}

#[test]
fn final_manifest_write_failure_leaves_m1_and_next_run_converges() {
    let t = tempfile::tempdir().unwrap();
    run(
        &RealFs,
        &t,
        "s",
        &[entry("scripts/a.sh", b"a"), entry("scripts/old.sh", b"o")],
    );
    let d = sd(&t, "s");
    let fs = FaultFs::new().on(
        Op::Rename,
        MANIFEST_FILE,
        2,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    run(&fs, &t, "s", &[entry("scripts/a.sh", b"a")]);
    assert_eq!(
        manifest_lines(&d).unwrap(),
        ["scripts/a.sh", "scripts/old.sh"],
        "M1 stays"
    );
    run(&RealFs, &t, "s", &[entry("scripts/a.sh", b"a")]);
    assert_eq!(manifest_lines(&d).unwrap(), ["scripts/a.sh"]);
}

#[test]
fn lock_failure_skips_only_that_skill() {
    let t = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(sd(&t, "a").join(LOCK_FILE)).unwrap();
    assert_eq!(
        run(&RealFs, &t, "a", &[entry("scripts/x.sh", b"x")]),
        BundleOutcome::Skipped
    );
    assert!(!sd(&t, "a").join("scripts").exists());
    assert_eq!(
        run(&RealFs, &t, "b", &[entry("scripts/x.sh", b"x")]),
        BundleOutcome::Completed
    );
}

#[cfg(unix)]
#[test]
fn symlinked_skill_dir_is_skipped_and_nothing_lands_at_the_target() {
    let t = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(t.path().join("skills")).unwrap();
    std::fs::create_dir_all(t.path().join("elsewhere")).unwrap();
    std::os::unix::fs::symlink(t.path().join("elsewhere"), sd(&t, "s")).unwrap();
    assert_eq!(
        run(&RealFs, &t, "s", &[entry("scripts/x.sh", b"x")]),
        BundleOutcome::Skipped
    );
    assert_eq!(
        std::fs::read_dir(t.path().join("elsewhere"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn lock_file_is_never_listed() {
    let t = tempfile::tempdir().unwrap();
    run(&RealFs, &t, "s", &[entry("scripts/x.sh", b"x")]);
    assert!(sd(&t, "s").join(LOCK_FILE).is_file());
    assert!(
        !manifest_lines(&sd(&t, "s"))
            .unwrap()
            .iter()
            .any(|l| l.contains(LOCK_FILE))
    );
}
