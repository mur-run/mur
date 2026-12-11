//! Spec §8 "browser regression" rows and the ensure_mur_skill wiring.

use super::super::{BundleTable, LEGACY_MARKER_FILE, RealFs, install_builtin_bundles};
use super::support::*;
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::PathBuf;

static TWO: &BundleTable = &[
    ("browser", "references/auth.md", b"A2", false),
    ("browser", "references/testing.md", b"T2", false),
];
static THREE: &BundleTable = &[
    ("browser", "references/auth.md", b"A2", false),
    ("browser", "references/automation.md", b"M2", false),
    ("browser", "references/testing.md", b"T2", false),
];

fn install(fs: &dyn super::super::BundleFs, t: &tempfile::TempDir, table: &'static BundleTable) {
    std::fs::create_dir_all(t.path().join("skills")).unwrap();
    install_builtin_bundles(
        fs,
        &SeqNamer::new(),
        &t.path().join("skills"),
        &["browser"],
        &HashSet::new(),
        table,
    );
}

fn bd(t: &tempfile::TempDir) -> PathBuf {
    t.path().join("skills/browser")
}

fn legacy(t: &tempfile::TempDir, files: &[&str]) {
    for f in files {
        write(&bd(t).join("references").join(f), "legacy");
    }
}

#[test]
fn ensure_mur_skill_installs_every_table_entry_byte_identical() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, root) = (tmp.path().join("home"), tmp.path().join("root"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    crate::cmd::sync_cmd::skill_install::ensure_mur_skill(&home, &root).unwrap();
    let table = crate::cmd::sync_cmd::skill_install::BUILTIN_SKILL_BUNDLES;
    assert!(!table.is_empty());
    for (skill, rel, bytes, _) in table {
        let p = root.join("skills").join(skill).join(rel);
        assert_eq!(
            std::fs::read(&p).unwrap(),
            *bytes,
            "{} must be installed",
            p.display()
        );
    }
}

#[test]
fn browser_references_keep_their_content_after_the_special_case_is_deleted() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, root) = (tmp.path().join("home"), tmp.path().join("root"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    crate::cmd::sync_cmd::skill_install::ensure_mur_skill(&home, &root).unwrap();
    let refs = root.join("skills/browser/references");
    let src: [(&str, &[u8]); 3] = [
        (
            "auth.md",
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../mur-browser/references/auth.md"
            )),
        ),
        (
            "testing.md",
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../mur-browser/references/testing.md"
            )),
        ),
        (
            "automation.md",
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../mur-browser/references/automation.md"
            )),
        ),
    ];
    for (name, bytes) in src {
        assert_eq!(std::fs::read(refs.join(name)).unwrap(), bytes, "{name}");
    }
}

#[test]
fn shadowed_skill_is_untouched_no_manifest_no_lock() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "browser");
    write(&d.join("skill.yaml"), "user");
    let shadowed: HashSet<&str> = ["browser"].into();
    install_builtin_bundles(
        &RealFs,
        &SeqNamer::new(),
        &t.path().join("skills"),
        &["browser"],
        &shadowed,
        TWO,
    );
    let names: Vec<_> = std::fs::read_dir(&d)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["skill.yaml"]);
}

#[test]
fn legacy_upgrade_with_one_reference_dropped_removes_it_and_commits() {
    let t = tempfile::tempdir().unwrap();
    legacy(&t, &["auth.md", "testing.md", "automation.md"]);
    install(&RealFs, &t, TWO);
    assert!(!bd(&t).join("references/automation.md").exists());
    assert_eq!(
        manifest_lines(&bd(&t)).unwrap(),
        ["references/auth.md", "references/testing.md"]
    );
    assert!(bd(&t).join(LEGACY_MARKER_FILE).is_file());
    assert_eq!(read_string(&bd(&t).join("references/auth.md")), "A2");
}

#[test]
fn absent_legacy_path_is_never_owned() {
    let t = tempfile::tempdir().unwrap();
    legacy(&t, &["auth.md", "testing.md"]);
    install(&RealFs, &t, TWO);
    assert!(
        !manifest_lines(&bd(&t))
            .unwrap()
            .contains(&"references/automation.md".to_string())
    );
    write(&bd(&t).join("references/automation.md"), "user");
    install(&RealFs, &t, TWO);
    assert_eq!(
        read_string(&bd(&t).join("references/automation.md")),
        "user"
    );
}

#[test]
fn migration_is_one_time_even_after_the_manifest_is_deleted() {
    let t = tempfile::tempdir().unwrap();
    legacy(&t, &["auth.md"]);
    install(&RealFs, &t, &[]);
    assert!(
        manifest_lines(&bd(&t)).is_none(),
        "empty final manifest deleted"
    );
    assert!(!bd(&t).join("references/auth.md").exists());
    write(&bd(&t).join("references/auth.md"), "user");
    install(&RealFs, &t, &[]);
    assert_eq!(
        read_string(&bd(&t).join("references/auth.md")),
        "user",
        "marker stops re-migration"
    );
}

/// The Critical case: M0 exists, step 4 writes a legacy path, kill before step 5.
#[test]
fn kill_after_step_4_with_m0_never_treats_the_fresh_file_as_legacy() {
    let t = tempfile::tempdir().unwrap();
    legacy(&t, &["auth.md"]);
    // write_new on the manifest temp: #1 is M0, #2 is M1.
    let fs = FaultFs::new().on(Op::WriteNew, ".mur-bundle-manifest", 2, Action::Kill);
    expect_kill(|| install(&fs, &t, TWO));
    assert_eq!(
        manifest_lines(&bd(&t)).unwrap(),
        ["references/auth.md"],
        "M0 on disk"
    );
    assert_eq!(
        read_string(&bd(&t).join("references/testing.md")),
        "T2",
        "written by step 4"
    );
    write(&bd(&t).join("references/testing.md"), "user edit");
    install(&RealFs, &t, TWO);
    assert_eq!(
        read_string(&bd(&t).join("references/testing.md")),
        "user edit",
        "conflict, not overwritten"
    );
    assert!(
        !manifest_lines(&bd(&t))
            .unwrap()
            .contains(&"references/testing.md".to_string())
    );
    install(&RealFs, &t, &[]); // a later release drops it
    assert_eq!(
        read_string(&bd(&t).join("references/testing.md")),
        "user edit",
        "never deleted"
    );
}

#[test]
fn kill_after_step_4_with_empty_old_valid_never_treats_the_fresh_file_as_legacy() {
    let t = tempfile::tempdir().unwrap();
    let fs = FaultFs::new().on(Op::WriteNew, ".mur-bundle-manifest", 1, Action::Kill);
    expect_kill(|| install(&fs, &t, TWO));
    assert!(manifest_lines(&bd(&t)).is_none());
    assert!(bd(&t).join(LEGACY_MARKER_FILE).is_file());
    install(&RealFs, &t, TWO);
    assert!(
        manifest_lines(&bd(&t)).is_none(),
        "both files are unlisted conflicts"
    );
    install(&RealFs, &t, &[]);
    assert!(bd(&t).join("references/auth.md").exists(), "never deleted");
}

#[test]
fn m0_is_on_disk_before_any_entry_is_written() {
    let t = tempfile::tempdir().unwrap();
    legacy(&t, &["auth.md", "testing.md"]);
    let fs = FaultFs::new().on(Op::WriteNew, "references/", 1, Action::Kill);
    expect_kill(|| install(&fs, &t, THREE));
    assert_eq!(
        manifest_lines(&bd(&t)).unwrap(),
        ["references/auth.md", "references/testing.md"]
    );
    assert!(!bd(&t).join("references/automation.md").exists());
    assert_eq!(read_string(&bd(&t).join("references/auth.md")), "legacy");
}

#[test]
fn inconclusive_probe_skips_then_migrates_once_the_error_clears() {
    let t = tempfile::tempdir().unwrap();
    legacy(&t, &["auth.md", "testing.md"]);
    let fs = FaultFs::new().on(
        Op::Lstat,
        "references/testing.md",
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    install(&fs, &t, &[]);
    assert!(manifest_lines(&bd(&t)).is_none() && !bd(&t).join(LEGACY_MARKER_FILE).exists());
    assert_eq!(read_string(&bd(&t).join("references/testing.md")), "legacy");
    install(&RealFs, &t, TWO);
    assert_eq!(
        manifest_lines(&bd(&t)).unwrap(),
        ["references/auth.md", "references/testing.md"]
    );
    assert_eq!(
        read_string(&bd(&t).join("references/testing.md")),
        "T2",
        "it was in M0, so MUR's"
    );
}
