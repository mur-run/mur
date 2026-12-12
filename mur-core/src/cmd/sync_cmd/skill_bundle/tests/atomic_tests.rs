//! Spec §5 step 4 and the §8 "Temp-file safety" and failure rows.

use super::super::atomic::{MAX_TEMP_ATTEMPTS, render_manifest, write_atomic, write_manifest};
use super::super::{MANIFEST_FILE, RealFs, TEMP_TAG};
use super::support::*;
use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::Path;

fn temp_leftovers(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(TEMP_TAG)
        })
        .count()
}

#[test]
fn writes_bytes_and_leaves_no_temp_file() {
    let t = tempfile::tempdir().unwrap();
    let dest = t.path().join("a.md");
    write_atomic(&RealFs, &SeqNamer::new(), &dest, b"hello", false).unwrap();
    assert_eq!(read_string(&dest), "hello");
    assert_eq!(temp_leftovers(t.path()), 0);
}

#[cfg(unix)]
#[test]
fn exec_entries_get_0755_and_others_are_not_executable() {
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir().unwrap();
    write_atomic(
        &RealFs,
        &SeqNamer::new(),
        &t.path().join("x.sh"),
        b"#!/bin/sh\n",
        true,
    )
    .unwrap();
    write_atomic(
        &RealFs,
        &SeqNamer::new(),
        &t.path().join("y.md"),
        b"y",
        false,
    )
    .unwrap();
    let mode = |n: &str| {
        std::fs::metadata(t.path().join(n))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode("x.sh"), 0o755);
    assert_eq!(mode("y.md") & 0o111, 0);
}

#[cfg(unix)]
#[test]
fn rename_replaces_a_symlink_at_the_destination_and_never_follows_it() {
    let t = tempfile::tempdir().unwrap();
    write(&t.path().join("outside"), "keep");
    std::os::unix::fs::symlink(t.path().join("outside"), t.path().join("a.md")).unwrap();
    write_atomic(
        &RealFs,
        &SeqNamer::new(),
        &t.path().join("a.md"),
        b"new",
        false,
    )
    .unwrap();
    assert!(
        !std::fs::symlink_metadata(t.path().join("a.md"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(read_string(&t.path().join("a.md")), "new");
    assert_eq!(read_string(&t.path().join("outside")), "keep");
}

#[cfg(unix)]
#[test]
fn planted_symlink_at_temp_name_is_skipped_and_its_target_unmodified() {
    let t = tempfile::tempdir().unwrap();
    write(&t.path().join("outside"), "keep");
    let planted = t.path().join(SeqNamer::name_at("a.md", 0));
    std::os::unix::fs::symlink(t.path().join("outside"), &planted).unwrap();
    write_atomic(
        &RealFs,
        &SeqNamer::new(),
        &t.path().join("a.md"),
        b"new",
        false,
    )
    .unwrap();
    assert_eq!(read_string(&t.path().join("outside")), "keep");
    assert_eq!(read_string(&t.path().join("a.md")), "new");
    assert!(
        std::fs::symlink_metadata(&planted).is_ok(),
        "MUR never removes a path it did not create"
    );
}

#[test]
fn every_attempt_colliding_fails_the_entry_and_removes_nothing() {
    let t = tempfile::tempdir().unwrap();
    for n in 0..u64::from(MAX_TEMP_ATTEMPTS) {
        write(&t.path().join(SeqNamer::name_at("a.md", n)), "planted");
    }
    let err = write_atomic(
        &RealFs,
        &SeqNamer::new(),
        &t.path().join("a.md"),
        b"x",
        false,
    )
    .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::AlreadyExists);
    assert!(!t.path().join("a.md").exists());
    assert_eq!(
        temp_leftovers(t.path()),
        MAX_TEMP_ATTEMPTS as usize,
        "planted files are untouched"
    );
}

#[test]
fn rename_failure_removes_own_temp_and_keeps_old_file() {
    let t = tempfile::tempdir().unwrap();
    write(&t.path().join("a.md"), "old");
    let fs = FaultFs::new().on(
        Op::Rename,
        "a.md",
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    assert!(write_atomic(&fs, &SeqNamer::new(), &t.path().join("a.md"), b"new", false).is_err());
    assert_eq!(read_string(&t.path().join("a.md")), "old");
    assert_eq!(temp_leftovers(t.path()), 0);
}

#[test]
fn chmod_failure_removes_own_temp_and_keeps_old_file() {
    let t = tempfile::tempdir().unwrap();
    write(&t.path().join("x.sh"), "old");
    let fs = FaultFs::new().on(
        Op::SetExec,
        "x.sh",
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    assert!(write_atomic(&fs, &SeqNamer::new(), &t.path().join("x.sh"), b"new", true).is_err());
    assert_eq!(read_string(&t.path().join("x.sh")), "old");
    assert_eq!(temp_leftovers(t.path()), 0);
}

#[test]
fn temp_create_failure_removes_nothing() {
    let t = tempfile::tempdir().unwrap();
    let fs = FaultFs::new().on(
        Op::WriteNew,
        "a.md",
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    assert!(write_atomic(&fs, &SeqNamer::new(), &t.path().join("a.md"), b"x", false).is_err());
    assert_eq!(
        fs.count(Op::RemoveFile, ""),
        0,
        "nothing MUR did not create is removed"
    );
}

#[test]
fn manifest_is_sorted_one_relpath_per_line() {
    let set: BTreeSet<String> = ["scripts/b.sh", "references/a.md"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(render_manifest(&set), "references/a.md\nscripts/b.sh\n");
}

#[test]
fn write_manifest_lands_at_the_manifest_path() {
    let t = tempfile::tempdir().unwrap();
    let set: BTreeSet<String> = ["scripts/a.sh".to_string()].into();
    write_manifest(&RealFs, &SeqNamer::new(), t.path(), &set).unwrap();
    assert_eq!(read_string(&t.path().join(MANIFEST_FILE)), "scripts/a.sh\n");
    assert_eq!(temp_leftovers(t.path()), 0);
}
