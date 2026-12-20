//! `mur skill install <local dir>` must carry the bundle's asset directories,
//! the same way `mur agent skill add` does.

use super::*;
use std::fs;
use tempfile::tempdir;

const YAML: &str = "name: bundled\nversion: 1.0.0\npublisher: human:t\ndescription: d\ncategory: context\ncontent:\n  abstract: a\n";

fn bundle(dir: &Path) -> std::path::PathBuf {
    fs::create_dir_all(dir.join("references")).unwrap();
    fs::write(dir.join("references/guide.md"), "ref").unwrap();
    fs::create_dir_all(dir.join("scripts/nested")).unwrap();
    fs::write(dir.join("scripts/nested/run.sh"), "echo").unwrap();
    fs::write(dir.join("unrelated.txt"), "not part of the bundle").unwrap();
    let yaml = dir.join("skill.yaml");
    fs::write(&yaml, YAML).unwrap();
    yaml
}

fn node_at(yaml_path: std::path::PathBuf) -> ResolvedNode {
    ResolvedNode {
        name: "bundled".into(),
        version: semver::Version::parse("1.0.0").unwrap(),
        yaml_path,
        manifest: mur_common::skill::parse_canonical(YAML).unwrap(),
    }
}

#[test]
fn local_install_copies_bundle_asset_dirs_only() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let registry = tmp.path().join("registry");
    fs::create_dir_all(&registry).unwrap();
    let yaml = bundle(&tmp.path().join("src"));

    install_resolved_node(&home, &registry, &node_at(yaml)).unwrap();

    let dir = global_skill_dir(&home, "bundled");
    assert_eq!(
        fs::read_to_string(dir.join("references/guide.md")).unwrap(),
        "ref"
    );
    assert!(
        dir.join("scripts/nested/run.sh").is_file(),
        "nested assets must recurse"
    );
    assert!(
        !dir.join("assets").exists(),
        "absent asset dirs are not invented"
    );
    assert!(
        !dir.join("unrelated.txt").exists(),
        "only the asset dirs travel, never the whole parent"
    );
}

#[test]
fn registry_install_does_not_copy_siblings() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let registry = tmp.path().join("registry");
    let yaml = bundle(&registry.join("skills/bundled/versions"));

    install_resolved_node(&home, &registry, &node_at(yaml)).unwrap();

    let dir = global_skill_dir(&home, "bundled");
    assert!(dir.join("skill.yaml").is_file());
    assert!(!dir.join("references").exists());
}
