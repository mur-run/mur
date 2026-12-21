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

    install_resolved_node(&home, &registry, &node_at(yaml), false).unwrap();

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

    install_resolved_node(&home, &registry, &node_at(yaml), false).unwrap();

    let dir = global_skill_dir(&home, "bundled");
    assert!(dir.join("skill.yaml").is_file());
    assert!(!dir.join("references").exists());
}

/// #2991: a registry reinstall over a local bundle must not silently keep or
/// drop its asset dirs — refuse, then replace wholesale on `--yes`.
fn local_then_registry(tmp: &Path) -> (std::path::PathBuf, std::path::PathBuf, ResolvedNode) {
    let home = tmp.join("home");
    let registry = tmp.join("registry");
    fs::create_dir_all(&registry).unwrap();
    install_resolved_node(&home, &registry, &node_at(bundle(&tmp.join("src"))), false).unwrap();
    let reg_yaml = registry.join("skills/bundled/versions/1.0.0.yaml");
    fs::create_dir_all(reg_yaml.parent().unwrap()).unwrap();
    fs::write(&reg_yaml, YAML).unwrap();
    (home, registry, node_at(reg_yaml))
}

#[test]
fn registry_reinstall_over_local_bundle_refuses_without_yes() {
    let tmp = tempdir().unwrap();
    let (home, registry, node) = local_then_registry(tmp.path());

    let err = check_asset_loss(&home, &registry, std::slice::from_ref(&node), false)
        .unwrap_err()
        .to_string();

    assert!(
        err.contains("references/") && err.contains("scripts/"),
        "{err}"
    );
    assert!(err.contains("--yes"), "{err}");
    let dir = global_skill_dir(&home, "bundled");
    assert!(
        dir.join("references/guide.md").is_file(),
        "nothing removed on refusal"
    );
}

#[test]
fn registry_reinstall_with_yes_removes_local_asset_dirs() {
    let tmp = tempdir().unwrap();
    let (home, registry, node) = local_then_registry(tmp.path());

    install_order(&home, &registry, std::slice::from_ref(&node), true).unwrap();

    let dir = global_skill_dir(&home, "bundled");
    assert!(dir.join("skill.yaml").is_file());
    assert!(!dir.join("references").exists());
    assert!(!dir.join("scripts").exists());
}

#[test]
fn local_reinstall_is_never_asked_about_asset_dirs() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let registry = tmp.path().join("registry");
    fs::create_dir_all(&registry).unwrap();
    let node = node_at(bundle(&tmp.path().join("src")));
    install_resolved_node(&home, &registry, &node, false).unwrap();

    check_asset_loss(&home, &registry, std::slice::from_ref(&node), false).unwrap();
}

/// Review of #2998: one refused node must stop the whole order before any
/// node is written — including dependencies that would install cleanly.
#[test]
fn a_refused_root_writes_no_dependency() {
    let tmp = tempdir().unwrap();
    let (home, registry, root) = local_then_registry(tmp.path());
    let dep_yaml = registry.join("skills/dep/versions/1.0.0.yaml");
    let dep_src = YAML.replace("name: bundled", "name: dep");
    fs::write(
        {
            fs::create_dir_all(dep_yaml.parent().unwrap()).unwrap();
            &dep_yaml
        },
        &dep_src,
    )
    .unwrap();
    let dep = ResolvedNode {
        name: "dep".into(),
        version: semver::Version::parse("1.0.0").unwrap(),
        yaml_path: dep_yaml,
        manifest: mur_common::skill::parse_canonical(&dep_src).unwrap(),
    };

    let err = install_order(&home, &registry, &[dep, root], false).unwrap_err();

    assert!(err.to_string().contains("--yes"), "{err}");
    assert!(
        !global_skill_dir(&home, "dep").exists(),
        "the dependency was written before the root was refused"
    );
    assert!(
        global_skill_dir(&home, "bundled")
            .join("scripts/nested/run.sh")
            .is_file()
    );
}

/// Review of #2998, blocker: the early check can pass on an empty dir and a
/// local install land before the registry write — the write must re-check.
#[test]
fn registry_node_rechecks_asset_loss_at_write_time() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let registry = tmp.path().join("registry");
    let reg_yaml = registry.join("skills/bundled/versions/1.0.0.yaml");
    fs::create_dir_all(reg_yaml.parent().unwrap()).unwrap();
    fs::write(&reg_yaml, YAML).unwrap();
    let reg = node_at(reg_yaml);

    check_asset_loss(&home, &registry, std::slice::from_ref(&reg), false).unwrap();
    install_resolved_node(
        &home,
        &registry,
        &node_at(bundle(&tmp.path().join("src"))),
        false,
    )
    .unwrap();

    let err = install_resolved_node(&home, &registry, &reg, false).unwrap_err();

    assert!(err.to_string().contains("--yes"), "{err}");
    let dir = global_skill_dir(&home, "bundled");
    assert!(dir.join("scripts/nested/run.sh").is_file(), "assets kept");
}
