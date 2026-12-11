//! Spec §5 steps 6–8 and the §8 "Final-manifest rule" table.

use super::super::finish::{
    cleanup_empty_dirs, final_manifest_set, remove_stale, write_final_manifest,
};
use super::super::state::plan_skill;
use super::super::{MANIFEST_FILE, RealFs};
use super::support::*;
use std::collections::BTreeSet;
use std::io::ErrorKind;

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn stale_owned_file_is_removed_and_user_file_survives() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(&d.join(MANIFEST_FILE), "scripts/old.sh\n");
    write(&d.join("scripts/old.sh"), "o");
    write(&d.join("scripts/user.sh"), "u");
    let plan = proceed(plan_skill(&RealFs, &d, "s", &[]));
    let removed = remove_stale(&RealFs, &d, "s", &plan, &set(&[]));
    assert_eq!(removed, set(&["scripts/old.sh"]));
    assert!(!d.join("scripts/old.sh").exists());
    assert_eq!(read_string(&d.join("scripts/user.sh")), "u");
}

#[cfg(unix)]
#[test]
fn stale_symlink_is_removed_and_its_target_survives() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(&t.path().join("outside"), "keep");
    write(&d.join(MANIFEST_FILE), "references/a.md\n");
    std::fs::create_dir_all(d.join("references")).unwrap();
    std::os::unix::fs::symlink(t.path().join("outside"), d.join("references/a.md")).unwrap();
    let plan = proceed(plan_skill(&RealFs, &d, "s", &[]));
    remove_stale(&RealFs, &d, "s", &plan, &set(&[]));
    assert!(std::fs::symlink_metadata(d.join("references/a.md")).is_err());
    assert_eq!(read_string(&t.path().join("outside")), "keep");
}

#[cfg(unix)]
#[test]
fn manifest_path_under_a_symlinked_parent_never_deletes_outside() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(&t.path().join("outside/f"), "keep");
    std::fs::create_dir_all(d.join("references")).unwrap();
    std::os::unix::fs::symlink(t.path().join("outside"), d.join("references/linkdir")).unwrap();
    write(&d.join(MANIFEST_FILE), "references/linkdir/f\n../x\n");
    let plan = proceed(plan_skill(&RealFs, &d, "s", &[]));
    remove_stale(&RealFs, &d, "s", &plan, &set(&[]));
    assert_eq!(read_string(&t.path().join("outside/f")), "keep");
}

#[test]
fn deferred_path_is_not_deleted_even_if_the_error_clears() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(&d.join(MANIFEST_FILE), "scripts/old.sh\n");
    write(&d.join("scripts/old.sh"), "o");
    // Fault only the first lstat on the destination: step 3 defers it,
    // every later call (step 6, step 8) sees the real file.
    let fs = FaultFs::new().on(
        Op::Lstat,
        "scripts/old.sh",
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    let plan = proceed(plan_skill(&fs, &d, "s", &[]));
    assert!(plan.deferred.contains("scripts/old.sh"));
    let removed = remove_stale(&fs, &d, "s", &plan, &set(&[]));
    assert!(removed.is_empty());
    assert!(d.join("scripts/old.sh").exists());
}

#[test]
fn failed_removal_stays_in_the_final_manifest() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(&d.join(MANIFEST_FILE), "scripts/old.sh\n");
    write(&d.join("scripts/old.sh"), "o");
    let plan = proceed(plan_skill(&RealFs, &d, "s", &[]));
    let fs = FaultFs::new().on(
        Op::RemoveFile,
        "scripts/old.sh",
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    assert!(remove_stale(&fs, &d, "s", &plan, &set(&[])).is_empty());
    let fin = final_manifest_set(&RealFs, &d, "s", &plan.old_kept, &plan.deferred);
    assert_eq!(fin, set(&["scripts/old.sh"]));
}

#[test]
fn empty_dirs_that_held_a_removed_file_are_removed_but_not_the_skill_dir() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(
        &d.join(MANIFEST_FILE),
        "scripts/lib/old.sh\nreferences/a.md\n",
    );
    write(&d.join("scripts/lib/old.sh"), "o");
    write(&d.join("references/a.md"), "a");
    write(&d.join("references/user.md"), "u");
    let plan = proceed(plan_skill(&RealFs, &d, "s", &[]));
    let removed = remove_stale(&RealFs, &d, "s", &plan, &set(&[]));
    cleanup_empty_dirs(&RealFs, &d, &removed);
    assert!(
        !d.join("scripts").exists(),
        "scripts/lib and scripts were emptied"
    );
    assert!(d.join("references/user.md").exists(), "non-empty dir kept");
    assert!(d.is_dir(), "skill dir is never removed");
}

/// §8 Final-manifest rule, one row per case.
#[test]
fn final_manifest_rule_table() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(&d.join("scripts/kept.sh"), "k"); // regular file → stays
    std::fs::create_dir_all(d.join("scripts/now-dir.sh")).unwrap(); // directory → drops
    // scripts/removed.sh and scripts/user-deleted.sh: NotFound → drop
    write(&d.join("scripts/err.sh"), "e"); // lstat error → stays
    // other/rejected: fails the resolver → drops
    let m1 = set(&[
        "scripts/kept.sh",
        "scripts/now-dir.sh",
        "scripts/removed.sh",
        "scripts/user-deleted.sh",
        "scripts/err.sh",
        "other/rejected",
        "scripts/deferred-gone.sh",
    ]);
    let deferred = set(&["scripts/deferred-gone.sh"]); // NotFound, but never re-checked
    let fs = FaultFs::new().on(
        Op::Lstat,
        "scripts/err.sh",
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    let fin = final_manifest_set(&fs, &d, "s", &m1, &deferred);
    assert_eq!(
        fin,
        set(&[
            "scripts/deferred-gone.sh",
            "scripts/err.sh",
            "scripts/kept.sh"
        ])
    );
}

#[test]
fn unknown_resolver_outcome_in_step_8_keeps_the_path() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    std::fs::create_dir_all(d.join("references")).unwrap();
    let fs = FaultFs::new().on(
        Op::Lstat,
        "references",
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    let fin = final_manifest_set(&fs, &d, "s", &set(&["references/a.md"]), &set(&[]));
    assert_eq!(fin, set(&["references/a.md"]));
}

#[test]
fn empty_final_set_deletes_the_manifest() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(&d.join(MANIFEST_FILE), "scripts/old.sh\n");
    write_final_manifest(&RealFs, &SeqNamer::new(), &d, &set(&[])).unwrap();
    assert!(!d.join(MANIFEST_FILE).exists());
}

#[test]
fn final_manifest_delete_failure_leaves_m1() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(&d.join(MANIFEST_FILE), "scripts/old.sh\n");
    let fs = FaultFs::new().on(
        Op::RemoveFile,
        MANIFEST_FILE,
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    assert!(write_final_manifest(&fs, &SeqNamer::new(), &d, &set(&[])).is_err());
    assert_eq!(read_string(&d.join(MANIFEST_FILE)), "scripts/old.sh\n");
}

#[test]
fn final_manifest_temp_collisions_retry_then_fail_leaving_m1() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(&d.join(MANIFEST_FILE), "scripts/a.sh\nscripts/b.sh\n");
    for n in 0..u64::from(super::super::atomic::MAX_TEMP_ATTEMPTS) {
        write(&d.join(SeqNamer::name_at(MANIFEST_FILE, n)), "planted");
    }
    assert!(write_final_manifest(&RealFs, &SeqNamer::new(), &d, &set(&["scripts/a.sh"])).is_err());
    assert_eq!(
        read_string(&d.join(MANIFEST_FILE)),
        "scripts/a.sh\nscripts/b.sh\n"
    );
}
