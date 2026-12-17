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

/// The chain the agent's own tools build: the store's root is derived from
/// its agent home, so an inert chain would grant nothing.
fn chain_for(home: &Path) -> crate::sandbox::launch_chain::LaunchChain {
    crate::sandbox::launch_chain::LaunchChain::new(home)
}

#[test]
fn an_agent_without_an_explicit_grant_reads_a_skill_manifest() {
    let (_t, root, manifest) = mur_home_with_skill();
    let home = root.join("agents/me");
    let fs = for_file_tools(FilesystemEntitlement::default(), &home);

    assert_eq!(decide_read(&fs, &manifest, &chain_for(&home)), Ok(()));
    assert!(
        can_read(&fs, &manifest, &chain_for(&home)),
        "the ask pre-send check"
    );
}

#[test]
fn the_skill_store_stays_read_only_for_the_file_tools() {
    let (_t, root, manifest) = mur_home_with_skill();
    let home = root.join("agents/me");
    let fs = for_file_tools(FilesystemEntitlement::default(), &home);
    let chain = chain_for(&home);

    assert!(check_write_entitlement(TEST_AGENT, &fs, &manifest, &chain).is_err());
    let fresh = manifest.with_file_name("new.md");
    assert!(check_write_entitlement(TEST_AGENT, &fs, &fresh, &chain).is_err());
}

/// The sandbox policy actually built for the agent: the other half of the
/// "one helper, two gates" claim. Deleting or redirecting the grant in
/// `sandbox::policy::build` must fail here, not just in production.
fn sandbox_for(home: &Path) -> crate::sandbox::policy::SandboxPolicy {
    let mut ent = mur_common::agent::AgentProfile::default_for_tests().entitlements;
    ent.filesystem = FilesystemEntitlement::default();
    crate::sandbox::policy::SandboxPolicy::from_entitlements(&ent, home)
}

#[test]
fn the_file_tools_and_the_sandbox_grant_the_same_read_only_root() {
    let (_t, root, _) = mur_home_with_skill();
    let home = root.join("agents/me");
    let want = crate::agent_paths::skills_root(&home).unwrap();
    assert_eq!(want, mur_common::skill::global_skills_root(&root));

    let fs = for_file_tools(FilesystemEntitlement::default(), &home);
    let probe = want.join("some-skill/SKILL.md");
    assert_eq!(
        decide_read(&fs, &probe, &chain_for(&home)),
        Ok(()),
        "file tools"
    );
    assert!(
        !under_any(&fs.write, &want),
        "file tools write: {:?}",
        fs.write
    );

    let policy = sandbox_for(&home);
    assert!(
        policy.fs_read.contains(&want),
        "sandbox: {:?}",
        policy.fs_read
    );
    assert!(
        !policy.fs_write.iter().any(|w| want.starts_with(w)),
        "sandbox write: {:?}",
        policy.fs_write
    );
}

/// The implicit skills grant names the store itself, nothing derived from
/// it: a linked worktree outside the store whose main checkout is a skill
/// directory stays unreadable, as it is in the sandbox (whose worktree
/// expansion runs before the skills grant is added).
#[test]
fn a_worktree_of_a_skill_checkout_is_not_granted_by_the_store() {
    let (_t, root, manifest) = mur_home_with_skill();
    let home = root.join("agents/me");
    let skill = manifest.parent().unwrap();
    let wt = root.join("elsewhere/wt");
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(skill)
            .output()
            .is_ok_and(|o| o.status.success())
    };
    if !git(&["init", "-q"]) {
        eprintln!("skipping: git unavailable");
        return;
    }
    let _ = git(&["config", "user.email", "t@example.com"]);
    let _ = git(&["config", "user.name", "t"]);
    let _ = git(&["add", "SKILL.md"]);
    let _ = git(&["commit", "-qm", "init"]);
    std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
    // Same policy as `repo_with_worktree`: a runner whose git cannot add
    // the worktree (seen on Windows CI) skips rather than fails.
    if !git(&["worktree", "add", "-q", wt.to_str().unwrap(), "-b", "feat"]) {
        eprintln!("skipping: git worktree add failed");
        return;
    }
    let in_wt = std::fs::canonicalize(&wt).unwrap().join("SKILL.md");

    let fs = for_file_tools(FilesystemEntitlement::default(), &home);
    let chain = crate::sandbox::launch_chain::LaunchChain::new(&home);
    assert_eq!(
        decide_read(&fs, &manifest, &chain),
        Ok(()),
        "the store itself"
    );
    assert_eq!(
        decide_read(&fs, &in_wt, &chain),
        Err((ReadRefusal::NoGrant, ""))
    );
    assert!(!can_read(&fs, &in_wt, &chain), "the ask pre-send check");
    // Only grants inside this test's mur home count: the runner's system
    // temp dir (where the fixture lives) is itself readable in the sandbox
    // on macOS CI, which says nothing about the skills grant.
    assert!(
        !sandbox_for(&home)
            .fs_read
            .iter()
            .filter(|r| r.starts_with(&root))
            .any(|r| in_wt.starts_with(r)),
        "the sandbox agrees"
    );

    // A grant the profile declares keeps the hop (#004).
    let declared = FilesystemEntitlement {
        read: vec![skill.to_string_lossy().into_owned()],
        ..FilesystemEntitlement::default()
    };
    let fs = for_file_tools(declared, &home);
    assert_eq!(decide_read(&fs, &in_wt, &chain), Ok(()));
}

/// A symlink the agent may write through (its scratch dir) that lands in
/// the store is judged by where it lands: still refused.
#[cfg(unix)]
#[test]
fn a_symlink_into_the_store_does_not_launder_a_write() {
    let (_t, root, manifest) = mur_home_with_skill();
    let home = root.join("agents/me");
    let fs = for_file_tools(FilesystemEntitlement::default(), &home);
    let scratch = crate::agent_paths::agent_scratch_dir(&home).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    let link = scratch.join("skill-link");
    std::os::unix::fs::symlink(manifest.parent().unwrap(), &link).unwrap();

    let through = std::fs::canonicalize(link.join("SKILL.md")).unwrap();
    assert_eq!(through, manifest);
    assert!(check_write_entitlement(TEST_AGENT, &fs, &through, &chain_for(&home)).is_err());
}
