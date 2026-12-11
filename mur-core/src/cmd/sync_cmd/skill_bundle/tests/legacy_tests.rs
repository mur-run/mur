//! Spec §5 step 3b and the §8 "browser regression" marker/M0 rows.

use super::super::legacy::commit_legacy;
use super::super::state::plan_skill;
use super::super::{LEGACY_MARKER_FILE, MANIFEST_FILE, RealFs};
use super::support::*;
use std::io::ErrorKind;

fn browser_with(t: &tempfile::TempDir, files: &[&str]) -> std::path::PathBuf {
    let d = skill_dir(t, "browser");
    for f in files {
        write(&d.join(f), "legacy");
    }
    d
}

#[test]
fn writes_m0_with_existing_legacy_files_then_marker() {
    let t = tempfile::tempdir().unwrap();
    let d = browser_with(&t, &["references/testing.md", "references/auth.md"]);
    let plan = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    commit_legacy(&RealFs, &SeqNamer::new(), &d, "browser", &plan).unwrap();
    assert_eq!(
        manifest_lines(&d).unwrap(),
        ["references/auth.md", "references/testing.md"]
    );
    assert_eq!(read_string(&d.join(LEGACY_MARKER_FILE)), "1\n");
}

#[test]
fn empty_old_valid_writes_marker_only() {
    let t = tempfile::tempdir().unwrap();
    let d = browser_with(&t, &[]);
    let plan = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    commit_legacy(&RealFs, &SeqNamer::new(), &d, "browser", &plan).unwrap();
    assert!(manifest_lines(&d).is_none(), "no M0 for an empty old_valid");
    assert!(d.join(LEGACY_MARKER_FILE).is_file());
}

#[test]
fn manifest_without_marker_gets_only_the_marker() {
    let t = tempfile::tempdir().unwrap();
    let d = browser_with(&t, &[]);
    write(&d.join(MANIFEST_FILE), "references/auth.md\n");
    let plan = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    commit_legacy(&RealFs, &SeqNamer::new(), &d, "browser", &plan).unwrap();
    assert_eq!(
        read_string(&d.join(MANIFEST_FILE)),
        "references/auth.md\n",
        "manifest untouched"
    );
    assert!(d.join(LEGACY_MARKER_FILE).is_file());
}

#[test]
fn m0_write_failure_skips_and_writes_nothing() {
    let t = tempfile::tempdir().unwrap();
    let d = browser_with(&t, &["references/auth.md"]);
    let plan = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    let fs = FaultFs::new().on(
        Op::Rename,
        MANIFEST_FILE,
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    assert!(commit_legacy(&fs, &SeqNamer::new(), &d, "browser", &plan).is_err());
    assert!(manifest_lines(&d).is_none());
    assert!(!d.join(LEGACY_MARKER_FILE).exists());
    // Next run repeats 3b from the same state.
    let again = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    commit_legacy(&RealFs, &SeqNamer::new(), &d, "browser", &again).unwrap();
    assert_eq!(manifest_lines(&d).unwrap(), ["references/auth.md"]);
}

#[test]
fn marker_create_failure_with_m0_on_disk_retries_only_the_marker() {
    let t = tempfile::tempdir().unwrap();
    let d = browser_with(&t, &["references/auth.md"]);
    let plan = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    let fs = FaultFs::new().on(
        Op::WriteNew,
        LEGACY_MARKER_FILE,
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    assert!(commit_legacy(&fs, &SeqNamer::new(), &d, "browser", &plan).is_err());
    assert_eq!(
        manifest_lines(&d).unwrap(),
        ["references/auth.md"],
        "M0 landed"
    );
    assert!(!d.join(LEGACY_MARKER_FILE).exists());
    // Next run: a user file at another legacy path is not picked up.
    write(&d.join("references/testing.md"), "user");
    let again = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    assert!(!again.old_valid.contains("references/testing.md"));
    commit_legacy(&RealFs, &SeqNamer::new(), &d, "browser", &again).unwrap();
    assert!(d.join(LEGACY_MARKER_FILE).is_file());
    assert_eq!(manifest_lines(&d).unwrap(), ["references/auth.md"]);
}

#[test]
fn marker_create_failure_with_empty_old_valid_repeats_the_full_probe() {
    let t = tempfile::tempdir().unwrap();
    let d = browser_with(&t, &[]);
    let plan = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    let fs = FaultFs::new().on(
        Op::WriteNew,
        LEGACY_MARKER_FILE,
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    assert!(commit_legacy(&fs, &SeqNamer::new(), &d, "browser", &plan).is_err());
    assert!(manifest_lines(&d).is_none() && !d.join(LEGACY_MARKER_FILE).exists());
    let again = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    assert!(matches!(
        again.legacy,
        super::super::state::LegacyAction::Commit { write_m0: false }
    ));
}

#[test]
fn marker_content_write_failure_is_not_a_failure() {
    let t = tempfile::tempdir().unwrap();
    let d = browser_with(&t, &[]);
    let plan = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    let fs = FaultFs::new().on(
        Op::WriteBytes,
        LEGACY_MARKER_FILE,
        1,
        Action::Fail(ErrorKind::Other),
    );
    commit_legacy(&fs, &SeqNamer::new(), &d, "browser", &plan).unwrap();
    assert_eq!(
        read_string(&d.join(LEGACY_MARKER_FILE)),
        "",
        "empty marker stays and counts"
    );
    let again = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    assert!(matches!(
        again.legacy,
        super::super::state::LegacyAction::None
    ));
}

#[test]
fn marker_already_exists_counts_as_success() {
    let t = tempfile::tempdir().unwrap();
    let d = browser_with(&t, &["references/auth.md"]);
    let plan = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    write(&d.join(LEGACY_MARKER_FILE), "partial"); // appeared after the probe
    commit_legacy(&RealFs, &SeqNamer::new(), &d, "browser", &plan).unwrap();
    assert_eq!(read_string(&d.join(LEGACY_MARKER_FILE)), "partial");
}

#[test]
fn m0_temp_name_collisions_retry_then_fail_that_write() {
    let t = tempfile::tempdir().unwrap();
    let d = browser_with(&t, &["references/auth.md"]);
    let plan = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    write(&d.join(SeqNamer::name_at(MANIFEST_FILE, 0)), "planted");
    commit_legacy(&RealFs, &SeqNamer::new(), &d, "browser", &plan).unwrap();
    assert_eq!(
        manifest_lines(&d).unwrap(),
        ["references/auth.md"],
        "retried with the next suffix"
    );

    let t2 = tempfile::tempdir().unwrap();
    let d2 = browser_with(&t2, &["references/auth.md"]);
    let plan2 = proceed(plan_skill(&RealFs, &d2, "browser", &[]));
    for n in 0..u64::from(super::super::atomic::MAX_TEMP_ATTEMPTS) {
        write(&d2.join(SeqNamer::name_at(MANIFEST_FILE, n)), "planted");
    }
    assert!(commit_legacy(&RealFs, &SeqNamer::new(), &d2, "browser", &plan2).is_err());
    assert!(manifest_lines(&d2).is_none() && !d2.join(LEGACY_MARKER_FILE).exists());
}

#[test]
fn crash_between_m0_and_marker_then_next_run_writes_marker_only() {
    let t = tempfile::tempdir().unwrap();
    let d = browser_with(&t, &["references/auth.md"]);
    let plan = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    let fs = FaultFs::new().on(Op::WriteNew, LEGACY_MARKER_FILE, 1, Action::Kill);
    expect_kill(|| commit_legacy(&fs, &SeqNamer::new(), &d, "browser", &plan));
    write(&d.join("references/testing.md"), "user");
    let again = proceed(plan_skill(&RealFs, &d, "browser", &[]));
    assert!(
        !again.old_valid.contains("references/testing.md"),
        "legacy list not consulted"
    );
    commit_legacy(&RealFs, &SeqNamer::new(), &d, "browser", &again).unwrap();
    assert!(d.join(LEGACY_MARKER_FILE).is_file());
}

#[test]
fn skill_without_legacy_action_is_a_no_op() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    let plan = proceed(plan_skill(&RealFs, &d, "s", &[]));
    commit_legacy(&RealFs, &SeqNamer::new(), &d, "s", &plan).unwrap();
    assert!(!d.join(LEGACY_MARKER_FILE).exists() && manifest_lines(&d).is_none());
}
