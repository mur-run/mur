//! Issue #2914: every agent reads the shared skill store, as the sandbox
//! already allows, but cannot write it through the file tools.

use super::*;

const TEST_AGENT: &str = "test-agent";

/// A canonical `<mur_home>` with an agent home for `me` and one installed
/// skill, returning the skill's `SKILL.md`.
fn mur_home_with_skill() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    std::fs::create_dir_all(root.join("agents/me")).unwrap();
    let skill = mur_common::skill::global_skill_dir(&root, "some-skill");
    std::fs::create_dir_all(&skill).unwrap();
    let manifest = skill.join("SKILL.md");
    std::fs::write(&manifest, "x").unwrap();
    (tmp, root, manifest)
}

fn chain() -> crate::sandbox::launch_chain::LaunchChain {
    crate::sandbox::launch_chain::LaunchChain::inert()
}

#[test]
fn an_agent_without_an_explicit_grant_reads_a_skill_manifest() {
    let (_t, root, manifest) = mur_home_with_skill();
    let fs = for_file_tools(FilesystemEntitlement::default(), &root.join("agents/me"));

    assert_eq!(decide_read(&fs, &manifest, &chain()), Ok(()));
    assert!(can_read(&fs, &manifest, &chain()), "the ask pre-send check");
}

#[test]
fn the_skill_store_stays_read_only_for_the_file_tools() {
    let (_t, root, manifest) = mur_home_with_skill();
    let fs = for_file_tools(FilesystemEntitlement::default(), &root.join("agents/me"));

    assert!(check_write_entitlement(TEST_AGENT, &fs, &manifest, &chain()).is_err());
    let fresh = manifest.with_file_name("new.md");
    assert!(check_write_entitlement(TEST_AGENT, &fs, &fresh, &chain()).is_err());
}

#[test]
fn the_file_tools_and_the_sandbox_take_the_root_from_one_helper() {
    let (_t, root, _) = mur_home_with_skill();
    let home = root.join("agents/me");
    let fs = for_file_tools(FilesystemEntitlement::default(), &home);
    let want = crate::agent_paths::skills_root(&home).unwrap();

    assert_eq!(want, mur_common::skill::global_skills_root(&root));
    assert!(
        fs.read.contains(&want.to_string_lossy().into_owned()),
        "{:?}",
        fs.read
    );
}
