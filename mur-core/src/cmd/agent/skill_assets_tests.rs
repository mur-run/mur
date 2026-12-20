//! Staged asset copy: all three dirs travel, reinstall replaces instead of
//! merging, and a bad bundle leaves the previous install untouched.

use super::*;
use std::fs;
use tempfile::tempdir;

/// Bundle at `dir` with all three asset dirs plus an unrelated sibling.
fn full_bundle(dir: &Path) -> PathBuf {
    for (rel, body) in [
        ("references/guide.md", "ref-v1"),
        ("scripts/nested/run.sh", "echo v1"),
        ("assets/logo.svg", "<svg/>"),
    ] {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }
    fs::write(dir.join("unrelated.txt"), "x").unwrap();
    let yaml = dir.join("skill.yaml");
    fs::write(&yaml, "name: t\n").unwrap();
    yaml
}

fn install(manifest: &Path, dest: &Path) -> Result<()> {
    stage_bundle_assets(manifest, dest)?.commit()
}

#[test]
fn copies_all_three_asset_dirs_and_nothing_else() {
    let tmp = tempdir().unwrap();
    let yaml = full_bundle(&tmp.path().join("src"));
    let dest = tmp.path().join("dest");

    install(&yaml, &dest).unwrap();

    assert_eq!(
        fs::read_to_string(dest.join("references/guide.md")).unwrap(),
        "ref-v1"
    );
    assert!(dest.join("scripts/nested/run.sh").is_file());
    assert_eq!(
        fs::read_to_string(dest.join("assets/logo.svg")).unwrap(),
        "<svg/>"
    );
    assert!(!dest.join("unrelated.txt").exists());
    assert!(!dest.join(STAGING_DIR).exists(), "staging is cleaned up");
}

#[test]
fn reinstall_replaces_instead_of_merging() {
    let tmp = tempdir().unwrap();
    let src = tmp.path().join("src");
    let yaml = full_bundle(&src);
    let dest = tmp.path().join("dest");
    install(&yaml, &dest).unwrap();

    // v2 drops scripts/ entirely and renames a reference.
    fs::remove_dir_all(src.join("scripts")).unwrap();
    fs::remove_file(src.join("references/guide.md")).unwrap();
    fs::write(src.join("references/guide-v2.md"), "ref-v2").unwrap();
    install(&yaml, &dest).unwrap();

    assert!(
        !dest.join("scripts").exists(),
        "dropped asset dir is removed"
    );
    assert!(
        !dest.join("references/guide.md").exists(),
        "stale file is removed"
    );
    assert!(dest.join("references/guide-v2.md").is_file());
    assert!(dest.join("assets/logo.svg").is_file());
}

#[cfg(unix)]
#[test]
fn symlinked_asset_root_is_refused_and_writes_nothing() {
    let tmp = tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.txt"), "s").unwrap();
    std::os::unix::fs::symlink(&outside, src.join("references")).unwrap();
    let yaml = src.join("skill.yaml");
    fs::write(&yaml, "name: t\n").unwrap();
    let dest = tmp.path().join("dest");

    assert!(stage_bundle_assets(&yaml, &dest).is_err());
    assert!(!dest.exists(), "a refused install creates nothing");
}

#[cfg(unix)]
#[test]
fn failed_reinstall_keeps_previous_assets() {
    let tmp = tempdir().unwrap();
    let src = tmp.path().join("src");
    let yaml = full_bundle(&src);
    let dest = tmp.path().join("dest");
    install(&yaml, &dest).unwrap();

    // v2 plants a nested symlink: staging must fail before anything moves.
    fs::write(src.join("scripts/new.sh"), "echo v2").unwrap();
    std::os::unix::fs::symlink(tmp.path(), src.join("scripts/nested/escape")).unwrap();

    assert!(stage_bundle_assets(&yaml, &dest).is_err());
    assert!(
        dest.join("scripts/nested/run.sh").is_file(),
        "old assets intact"
    );
    assert!(!dest.join("scripts/new.sh").exists(), "no partial v2 files");
    assert!(!dest.join(STAGING_DIR).exists());
}

#[test]
fn dropping_uncommitted_stage_leaves_install_untouched() {
    let tmp = tempdir().unwrap();
    let src = tmp.path().join("src");
    let yaml = full_bundle(&src);
    let dest = tmp.path().join("dest");
    install(&yaml, &dest).unwrap();

    fs::write(src.join("references/guide.md"), "ref-v2").unwrap();
    drop(stage_bundle_assets(&yaml, &dest).unwrap());

    assert_eq!(
        fs::read_to_string(dest.join("references/guide.md")).unwrap(),
        "ref-v1"
    );
    assert!(!dest.join(STAGING_DIR).exists());
}

#[test]
fn bare_file_name_means_current_dir() {
    assert_eq!(bundle_src_dir(Path::new("skill.yaml")), PathBuf::from("."));
    assert_eq!(
        bundle_src_dir(Path::new("/a/b/skill.yaml")),
        PathBuf::from("/a/b")
    );
}
