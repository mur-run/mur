//! Spec §5 "Path safety" and the §8 "Path resolver" row.

use super::super::RealFs;
use super::super::resolver::{AncestorMode, Resolved, check_relpath_str, resolve};
use super::support::*;

#[test]
fn raw_string_rejections() {
    for bad in [
        "scripts/a/./b",
        "references/a//b",
        "references/a\\b",
        "scripts/a/",
        "scripts/a\0b",
        "scripts/foo\nscripts/user",
        "scripts/foo\rscripts/user",
        "../x",
        "./x",
        "/abs/x",
        "other/x",
        "scripts",
        "",
    ] {
        assert!(check_relpath_str(bad).is_err(), "{bad:?} must be rejected");
    }
}

#[test]
fn accepts_normal_paths_under_the_three_roots() {
    for ok in ["scripts/a.sh", "references/lib/util.md", "assets/.hidden/x"] {
        assert!(check_relpath_str(ok).is_ok(), "{ok:?} must be accepted");
    }
}

#[test]
fn inspect_with_missing_ancestor_accepts_and_creates_nothing() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    assert!(matches!(
        resolve(&RealFs, &d, "scripts/lib/x.sh", AncestorMode::Inspect),
        Resolved::Accepted
    ));
    assert!(!d.join("scripts").exists());
}

#[test]
fn write_creates_missing_ancestors_one_level_at_a_time() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    let fs = FaultFs::new();
    assert!(matches!(
        resolve(&fs, &d, "scripts/lib/x.sh", AncestorMode::Write),
        Resolved::Accepted
    ));
    assert!(d.join("scripts/lib").is_dir());
    assert_eq!(
        fs.count(Op::CreateDir, "scripts"),
        2,
        "one non-recursive create_dir per level"
    );
}

#[test]
fn non_directory_ancestor_is_rejected() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(&d.join("scripts"), "a file, not a dir");
    assert!(matches!(
        resolve(&RealFs, &d, "scripts/x.sh", AncestorMode::Write),
        Resolved::Rejected(_)
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_ancestor_is_rejected_and_outside_untouched() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    let outside = t.path().join("outside");
    write(&outside.join("f"), "keep");
    std::fs::create_dir(d.join("references")).unwrap();
    std::os::unix::fs::symlink(&outside, d.join("references/linkdir")).unwrap();
    for mode in [AncestorMode::Inspect, AncestorMode::Write] {
        assert!(matches!(
            resolve(&RealFs, &d, "references/linkdir/f", mode),
            Resolved::Rejected(_)
        ));
    }
    assert_eq!(read_string(&outside.join("f")), "keep");
}

#[cfg(unix)]
#[test]
fn symlinked_bundle_root_rejects_every_path_under_it() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    let outside = t.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, d.join("references")).unwrap();
    for rel in ["references/a.md", "references/x/b.md"] {
        assert!(matches!(
            resolve(&RealFs, &d, rel, AncestorMode::Write),
            Resolved::Rejected(_)
        ));
    }
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn hidden_ancestor_directory_is_handled_by_the_ancestor_check() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    std::fs::create_dir_all(d.join("assets/.cache")).unwrap();
    assert!(matches!(
        resolve(&RealFs, &d, "assets/.cache/x", AncestorMode::Inspect),
        Resolved::Accepted
    ));
}

#[test]
fn transient_ancestor_error_is_unknown_not_rejected() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    std::fs::create_dir(d.join("references")).unwrap();
    let fs = FaultFs::new().on(
        Op::Lstat,
        "references",
        1,
        Action::Fail(std::io::ErrorKind::PermissionDenied),
    );
    assert!(matches!(
        resolve(&fs, &d, "references/a.md", AncestorMode::Inspect),
        Resolved::Unknown(_)
    ));
}
