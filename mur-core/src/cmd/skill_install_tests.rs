use super::*;
use tempfile::tempdir;

// Regression: install runs inside `mur`'s tokio runtime; the old
// `Handle::try_current()` + `block_on` panicked ("Cannot start a runtime
// from within a runtime"). `block_on_isolated` must complete instead.
#[tokio::test]
async fn block_on_isolated_runs_inside_ambient_runtime() {
    let out = block_on_isolated(|| async { 1 + 1 }).expect("no panic inside runtime");
    assert_eq!(out, 2);
}

fn node(name: &str, version: &str) -> ResolvedNode {
    let yaml = format!(
        "name: {name}\nversion: {version}\npublisher: human:t\ndescription: d\ncategory: context\ncontent:\n  abstract: a\n"
    );
    ResolvedNode {
        name: name.into(),
        version: semver::Version::parse(version).unwrap(),
        yaml_path: std::path::PathBuf::from("/nonexistent/skill.yaml"),
        manifest: mur_common::skill::parse_canonical(&yaml).unwrap(),
    }
}

/// #960 option 1: `mur skill install` must leave a drift baseline keyed by
/// NAME, not only the hash-keyed allow-list entry.
///
/// The hash-keyed entry cannot detect drift by construction — a changed
/// skill simply lands under a different key, so there is nothing to compare
/// against. Only an entry that survives the version change can answer "did
/// this change since last time", which is what keying by name buys.
#[test]
fn install_writes_a_name_keyed_drift_baseline() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let n = node("demo", "1.0.0");
    let registry = home.join("registry");
    std::fs::create_dir_all(&registry).unwrap();

    install_resolved_node(home, &registry, &n, false).unwrap();

    let trust = SkillTrustStore::load(home).unwrap();
    let hash = content_hash_for_trust(&n.manifest).unwrap();

    // Load-time allow-list entry, keyed by content hash.
    assert!(
        trust.entries.contains_key(&hash),
        "hash-keyed entry missing: {:?}",
        trust.entries.keys().collect::<Vec<_>>()
    );

    // Drift baseline, keyed by name, carrying a COMPARABLE content hash.
    let baseline = trust
        .entries
        .get("demo")
        .expect("no name-keyed drift baseline was written");
    assert_eq!(
        baseline.content_sha256, hash,
        "the baseline must pin the trust-domain hash, or it cannot be \
         compared against what registry-add pins"
    );
    assert_eq!(baseline.version, "1.0.0");
}

/// ...and the baseline is what makes a later content change detectable.
/// Same name, same version, different content — previously invisible.
#[test]
fn the_baseline_makes_a_later_content_change_detectable() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let registry = home.join("registry");
    std::fs::create_dir_all(&registry).unwrap();

    let first = node("demo", "1.0.0");
    install_resolved_node(home, &registry, &first, false).unwrap();
    let baseline = SkillTrustStore::load(home)
        .unwrap()
        .entries
        .get("demo")
        .unwrap()
        .content_sha256
        .clone();

    // The publisher rewrites the skill body without bumping the version.
    let mut second = node("demo", "1.0.0");
    second.manifest.description = "something else entirely".into();
    let new_hash = content_hash_for_trust(&second.manifest).unwrap();

    assert_ne!(
        baseline, new_hash,
        "a content rewrite must move the trust hash, or drift is undetectable"
    );
}

/// A registry install writes an `origin*`-stamped manifest, and the loader
/// keys trust off what is on disk. If the allow-list entry is keyed by the
/// pre-stamp manifest the lookup misses and every registry skill loads
/// Sandboxed, while `mur skill list` (name lookup) still says Verified.
#[test]
fn registry_install_is_trusted_when_loaded_back_from_disk() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let registry = home.join("registry");
    std::fs::create_dir_all(&registry).unwrap();
    let mut n = node("demo", "1.0.0");
    n.yaml_path = registry.join("skills/demo/versions/1.0.0.yaml");

    install_resolved_node(home, &registry, &n, false).unwrap();

    let on_disk = mur_common::skill::read_from_dir(&global_skill_dir(home, "demo")).unwrap();
    assert!(on_disk.origin.is_some(), "precondition: origin is stamped");

    let loaded = mur_common::skill::load_all(home, "a1");
    let s = loaded
        .iter()
        .find(|s| s.name == "demo")
        .expect("not loaded");
    assert_eq!(
        s.trust,
        TrustLevel::Verified,
        "registry install lost its trust"
    );

    // The drift baseline stays in the registry manifest's trust domain,
    // which is what `registry-add` compares against.
    let trust = SkillTrustStore::load(home).unwrap();
    assert_eq!(
        trust.entries["demo"].content_sha256,
        content_hash_for_trust(&n.manifest).unwrap()
    );
}

#[test]
fn registry_install_stamps_origin() {
    let yaml = "name: t\nversion: 1.2.0\npublisher: human:mur-official\ndescription: d\ncategory: workflow\ncontent:\n  abstract: a\n";
    let mut m: SkillManifest = mur_common::skill::parse_canonical(yaml).unwrap();
    stamp_registry_origin(&mut m);
    assert_eq!(m.origin.as_deref(), Some("registry:human:mur-official/t"));
    assert_eq!(m.origin_version.as_deref(), Some("1.2.0"));
    assert_eq!(
        m.origin_hash.as_deref().unwrap(),
        mur_common::skill::hash::content_hash_for_origin(&m).unwrap()
    );
}

#[test]
fn safe_skill_dir_rejects_traversal_names() {
    let home = tempdir().unwrap();
    // Separator/absolute forms (the dangerous traversal) are refused.
    for bad in ["../evil", "a/b", "../../etc/x", "a\\b", "/abs", ""] {
        assert!(
            safe_skill_dir(home.path(), bad).is_err(),
            "{bad:?} should be rejected"
        );
    }
    // A normal name resolves under the skills dir.
    let dir = safe_skill_dir(home.path(), "web-search").unwrap();
    assert!(dir.starts_with(home.path().join("skills")));
}

#[test]
fn valid_yaml_parses_and_validates() {
    let yaml = r#"
name: test
version: 1.0.0
publisher: human:t
description: t
category: context
content:
  abstract: a
  context: b
"#;
    let m = mur_common::skill::parse_canonical(yaml).unwrap();
    mur_common::skill::validate(&m).unwrap();
}

#[test]
fn malformed_agent_urls_are_rejected() {
    let home = tempdir().unwrap();
    let cases = [
        ("agent://noslash", "expected agent://"),
        ("agent://", "expected agent://"),
        ("agent:///emptyagent", "non-empty"),
        ("agent://emptyskill/", "non-empty"),
    ];
    for (input, expected_substr) in cases {
        let err = cmd_install(home.path(), "https://example.com/registry", input).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains(expected_substr),
            "case {input:?}: expected '{expected_substr}' in '{msg}'"
        );
    }
}
