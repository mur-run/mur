//! Spec §5 step 3 and the §8 rows on manifest reads, classification,
//! ownership and the legacy probe.

use super::super::state::{LegacyAction, ManifestState, Step3, plan_skill, read_manifest};
use super::super::{LEGACY_MARKER_FILE, MANIFEST_FILE, RealFs};
use super::support::*;
use std::collections::BTreeSet;
use std::io::ErrorKind;

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn with_manifest(t: &tempfile::TempDir, name: &str, lines: &str) -> std::path::PathBuf {
    let d = skill_dir(t, name);
    write(&d.join(MANIFEST_FILE), lines);
    d
}

// ---- manifest reads ----

#[test]
fn missing_manifest_is_a_first_install() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    assert_eq!(read_manifest(&RealFs, &d).unwrap(), ManifestState::Missing);
    let p = proceed(plan_skill(&RealFs, &d, "s", &[entry("scripts/a.sh", b"x")]));
    assert!(p.old_valid.is_empty());
    assert_eq!(p.writable.len(), 1);
}

#[test]
fn empty_and_duplicate_manifest_lines_are_ignored() {
    let t = tempfile::tempdir().unwrap();
    let d = with_manifest(&t, "s", "scripts/a.sh\n\nscripts/a.sh\nreferences/b.md\n");
    assert_eq!(
        read_manifest(&RealFs, &d).unwrap(),
        ManifestState::Present(set(&["references/b.md", "scripts/a.sh"]))
    );
}

#[test]
fn non_utf8_manifest_skips_the_skill() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    std::fs::write(d.join(MANIFEST_FILE), [0xff, 0xfe, b'\n']).unwrap();
    assert!(matches!(plan_skill(&RealFs, &d, "s", &[]), Step3::Skip(_)));
}

#[test]
fn manifest_that_is_a_directory_skips_the_skill() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    std::fs::create_dir(d.join(MANIFEST_FILE)).unwrap();
    assert!(matches!(plan_skill(&RealFs, &d, "s", &[]), Step3::Skip(_)));
}

#[test]
fn unreadable_manifest_skips_the_skill_and_leaves_it_unchanged() {
    let t = tempfile::tempdir().unwrap();
    let d = with_manifest(&t, "s", "scripts/a.sh\n");
    let fs = FaultFs::new().on(
        Op::Read,
        MANIFEST_FILE,
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    assert!(matches!(plan_skill(&fs, &d, "s", &[]), Step3::Skip(_)));
    assert_eq!(read_string(&d.join(MANIFEST_FILE)), "scripts/a.sh\n");
}

#[test]
fn rejected_manifest_lines_are_dropped_from_ownership() {
    let t = tempfile::tempdir().unwrap();
    let d = with_manifest(
        &t,
        "s",
        "../x\n./x\n/abs/x\nother/x\nscripts/a/./b\nscripts/ok.sh\n",
    );
    write(&d.join("scripts/ok.sh"), "mine");
    let p = proceed(plan_skill(&RealFs, &d, "s", &[]));
    assert_eq!(p.old_valid, set(&["scripts/ok.sh"]));
    assert_eq!(p.old_kept, set(&["scripts/ok.sh"]));
    assert_eq!(p.rejected.len(), 5);
}

// ---- destination classification (spec §5 step 3 table) ----

#[test]
fn absent_destination_is_writable_whether_owned_or_not() {
    let t = tempfile::tempdir().unwrap();
    let d = with_manifest(&t, "s", "scripts/owned.sh\n");
    let new = [
        entry("scripts/owned.sh", b"1"),
        entry("scripts/fresh.sh", b"2"),
    ];
    let p = proceed(plan_skill(&RealFs, &d, "s", &new));
    assert_eq!(p.writable, new.to_vec());
    assert!(p.conflicts.is_empty() && p.blocked.is_empty());
}

#[test]
fn owned_regular_file_is_writable_even_if_user_edited() {
    let t = tempfile::tempdir().unwrap();
    let d = with_manifest(&t, "s", "references/a.md\n");
    write(&d.join("references/a.md"), "user edit");
    let p = proceed(plan_skill(
        &RealFs,
        &d,
        "s",
        &[entry("references/a.md", b"new")],
    ));
    assert_eq!(p.writable.len(), 1);
}

#[test]
fn unlisted_regular_file_is_a_conflict_even_when_byte_identical() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(&d.join("references/a.md"), "same");
    let p = proceed(plan_skill(
        &RealFs,
        &d,
        "s",
        &[entry("references/a.md", b"same")],
    ));
    assert!(p.writable.is_empty());
    assert_eq!(p.conflicts, set(&["references/a.md"]));
    assert!(!p.old_kept.contains("references/a.md"), "never adopted");
}

#[cfg(unix)]
#[test]
fn owned_symlink_is_writable_and_unlisted_symlink_is_a_conflict() {
    let t = tempfile::tempdir().unwrap();
    let d = with_manifest(&t, "s", "references/owned.md\n");
    write(&t.path().join("outside"), "keep");
    std::fs::create_dir_all(d.join("references")).unwrap();
    std::os::unix::fs::symlink(t.path().join("outside"), d.join("references/owned.md")).unwrap();
    std::os::unix::fs::symlink(t.path().join("outside"), d.join("references/foreign.md")).unwrap();
    let new = [
        entry("references/owned.md", b"1"),
        entry("references/foreign.md", b"2"),
    ];
    let p = proceed(plan_skill(&RealFs, &d, "s", &new));
    assert_eq!(p.writable, vec![new[0]]);
    assert_eq!(p.conflicts, set(&["references/foreign.md"]));
}

/// Directory case 1 of 2: **blocked** (owned path, destination is a directory).
#[test]
fn owned_path_that_is_now_a_directory_is_blocked_and_dropped_silently() {
    let t = tempfile::tempdir().unwrap();
    let d = with_manifest(&t, "s", "references/a.md\nreferences/gone.md\n");
    std::fs::create_dir_all(d.join("references/a.md")).unwrap();
    std::fs::create_dir_all(d.join("references/gone.md")).unwrap();
    let p = proceed(plan_skill(
        &RealFs,
        &d,
        "s",
        &[entry("references/a.md", b"x")],
    ));
    assert_eq!(p.blocked, set(&["references/a.md", "references/gone.md"]));
    assert!(p.conflicts.is_empty(), "blocked is never a conflict");
    assert!(p.writable.is_empty(), "blocked paths are not written");
    assert!(p.old_kept.is_empty(), "blocked paths lose ownership");
    assert!(p.deferred.is_empty());
    assert!(
        d.join("references/a.md").is_dir(),
        "the user's directory is untouched"
    );
}

/// Directory case 2 of 2: **conflict** (unlisted path, destination is a directory).
#[test]
fn unlisted_path_that_is_a_directory_is_a_conflict_not_blocked() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    std::fs::create_dir_all(d.join("scripts/a.sh")).unwrap();
    let p = proceed(plan_skill(&RealFs, &d, "s", &[entry("scripts/a.sh", b"x")]));
    assert_eq!(p.conflicts, set(&["scripts/a.sh"]));
    assert!(p.blocked.is_empty(), "conflict is never blocked");
    assert!(p.writable.is_empty());
    assert!(!p.old_kept.contains("scripts/a.sh"));
    assert!(d.join("scripts/a.sh").is_dir());
}

#[test]
fn lstat_error_on_an_unlisted_new_path_is_a_conflict_not_absent() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    let fs = FaultFs::new().on(
        Op::Lstat,
        "scripts/a.sh",
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    let p = proceed(plan_skill(&fs, &d, "s", &[entry("scripts/a.sh", b"x")]));
    assert_eq!(p.conflicts, set(&["scripts/a.sh"]));
    assert!(p.writable.is_empty());
}

#[test]
fn lstat_error_on_owned_paths_defers_and_keeps_ownership() {
    let t = tempfile::tempdir().unwrap();
    let d = with_manifest(&t, "s", "scripts/kept.sh\nscripts/stale.sh\n");
    let fs = FaultFs::new()
        .on(
            Op::Lstat,
            "scripts/kept.sh",
            1,
            Action::Fail(ErrorKind::PermissionDenied),
        )
        .on(
            Op::Lstat,
            "scripts/stale.sh",
            1,
            Action::Fail(ErrorKind::PermissionDenied),
        );
    let p = proceed(plan_skill(&fs, &d, "s", &[entry("scripts/kept.sh", b"x")]));
    assert_eq!(p.deferred, set(&["scripts/kept.sh", "scripts/stale.sh"]));
    assert_eq!(p.old_kept, set(&["scripts/kept.sh", "scripts/stale.sh"]));
    assert!(p.writable.is_empty(), "a deferred path is not written");
    assert!(p.conflicts.is_empty(), "a deferred path is not a conflict");
}

#[test]
fn unknown_resolver_outcome_on_an_owned_path_defers_it() {
    let t = tempfile::tempdir().unwrap();
    let d = with_manifest(&t, "s", "references/a.md\n");
    std::fs::create_dir_all(d.join("references")).unwrap();
    let fs = FaultFs::new().on(
        Op::Lstat,
        "references",
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    let p = proceed(plan_skill(&fs, &d, "s", &[]));
    assert_eq!(p.deferred, set(&["references/a.md"]));
    assert_eq!(p.old_kept, set(&["references/a.md"]));
}

#[cfg(unix)]
#[test]
fn new_path_under_a_symlinked_parent_is_rejected_not_written() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    std::fs::create_dir_all(t.path().join("outside")).unwrap();
    std::fs::create_dir_all(d.join("references")).unwrap();
    std::os::unix::fs::symlink(t.path().join("outside"), d.join("references/linkdir")).unwrap();
    let p = proceed(plan_skill(
        &RealFs,
        &d,
        "s",
        &[entry("references/linkdir/f", b"x")],
    ));
    assert!(p.writable.is_empty());
    assert_eq!(p.rejected, set(&["references/linkdir/f"]));
}

// ---- one-time legacy probe ----

#[test]
fn legacy_probe_uses_existing_regular_files_only() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "browser");
    write(&d.join("references/auth.md"), "a");
    write(&d.join("references/testing.md"), "t");
    let p = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    assert_eq!(
        p.old_valid,
        set(&["references/auth.md", "references/testing.md"])
    );
    assert_eq!(p.legacy, LegacyAction::Commit { write_m0: true });
}

#[test]
fn legacy_probe_with_no_files_commits_marker_only() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "browser");
    let p = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    assert!(p.old_valid.is_empty());
    assert_eq!(p.legacy, LegacyAction::Commit { write_m0: false });
}

#[test]
fn manifest_without_marker_does_not_consult_the_legacy_list() {
    let t = tempfile::tempdir().unwrap();
    let d = with_manifest(&t, "browser", "references/auth.md\n");
    write(
        &d.join("references/testing.md"),
        "user file at a legacy path",
    );
    let p = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    assert_eq!(p.old_valid, set(&["references/auth.md"]));
    assert_eq!(p.legacy, LegacyAction::Commit { write_m0: false });
}

#[test]
fn zero_byte_marker_counts_and_disables_the_legacy_list() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "browser");
    write(&d.join(LEGACY_MARKER_FILE), "");
    write(&d.join("references/auth.md"), "user file");
    let p = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    assert!(p.old_valid.is_empty());
    assert_eq!(p.legacy, LegacyAction::None);
}

#[test]
fn marker_that_is_a_directory_skips_the_skill() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "browser");
    std::fs::create_dir(d.join(LEGACY_MARKER_FILE)).unwrap();
    assert!(matches!(
        plan_skill(&RealFs, &d, "browser", &[]),
        Step3::Skip(_)
    ));
}

#[test]
fn inconclusive_legacy_probe_skips_the_skill() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "browser");
    write(&d.join("references/auth.md"), "a");
    let fs = FaultFs::new().on(
        Op::Lstat,
        "references/testing.md",
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    assert!(matches!(
        plan_skill(&fs, &d, "browser", &[]),
        Step3::Skip(_)
    ));
}

#[test]
fn skill_without_legacy_list_never_migrates() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(&d.join("references/auth.md"), "user file");
    let p = proceed(plan_skill(&RealFs, &d, "s", &[]));
    assert!(p.old_valid.is_empty());
    assert_eq!(p.legacy, LegacyAction::None);
}
