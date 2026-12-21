//! Issue #2995: every agent reads the fleet definitions (`fleet.yaml`,
//! `assets/`), as the sandbox already allows, but cannot write them through
//! the file tools.

use super::*;

const TEST_AGENT: &str = "test-agent";

/// A canonical `<mur_home>` with an agent home for `me` and one fleet that
/// ships an asset, returning the asset path.
fn mur_home_with_fleet_asset() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    std::fs::create_dir_all(root.join("agents/me")).unwrap();
    let fleet = root.join(mur_common::paths::FLEETS).join("acme");
    std::fs::create_dir_all(fleet.join("assets")).unwrap();
    std::fs::write(fleet.join("fleet.yaml"), "name: acme\n").unwrap();
    let asset = fleet.join("assets/README.md");
    std::fs::write(&asset, "x").unwrap();
    (tmp, root, asset)
}

/// The chain the agent's own tools build: the root is derived from its agent
/// home, so an inert chain would grant nothing.
fn chain_for(home: &Path) -> crate::sandbox::launch_chain::LaunchChain {
    crate::sandbox::launch_chain::LaunchChain::new(home)
}

/// The sandbox policy actually built for the agent: the other half of the
/// "one helper, two gates" claim.
fn sandbox_for(home: &Path) -> crate::sandbox::policy::SandboxPolicy {
    let mut ent = mur_common::agent::AgentProfile::default_for_tests().entitlements;
    ent.filesystem = FilesystemEntitlement::default();
    crate::sandbox::policy::SandboxPolicy::from_entitlements(&ent, home)
}

#[test]
fn a_member_without_an_explicit_grant_reads_a_fleet_asset() {
    let (_t, root, asset) = mur_home_with_fleet_asset();
    let home = root.join("agents/me");
    let fs = for_file_tools(FilesystemEntitlement::default(), &home);
    let chain = chain_for(&home);

    assert_eq!(decide_read(&fs, &asset, &chain), Ok(()));
    let yaml = asset.parent().unwrap().with_file_name("fleet.yaml");
    assert_eq!(decide_read(&fs, &yaml, &chain), Ok(()), "fleet.yaml");
    assert!(can_read(&fs, &asset, &chain), "the ask pre-send check");
}

#[test]
fn the_fleet_definitions_stay_read_only_for_the_file_tools() {
    let (_t, root, asset) = mur_home_with_fleet_asset();
    let home = root.join("agents/me");
    let fs = for_file_tools(FilesystemEntitlement::default(), &home);
    let chain = chain_for(&home);
    let fleet = asset.parent().unwrap().parent().unwrap();

    assert!(check_write_entitlement(TEST_AGENT, &fs, &asset, &chain).is_err());
    let yaml = fleet.join("fleet.yaml");
    assert!(check_write_entitlement(TEST_AGENT, &fs, &yaml, &chain).is_err());
    // The operator's kill-switch must not be clearable or plantable.
    let stopped = fleet.join(".stopped");
    assert!(check_write_entitlement(TEST_AGENT, &fs, &stopped, &chain).is_err());
}

#[test]
fn the_file_tools_and_the_sandbox_grant_the_same_read_only_root() {
    let (_t, root, _) = mur_home_with_fleet_asset();
    let home = root.join("agents/me");
    let want = crate::agent_paths::fleets_root(&home).unwrap();
    assert_eq!(want, root.join(mur_common::paths::FLEETS));

    let fs = for_file_tools(FilesystemEntitlement::default(), &home);
    let probe = want.join("acme/assets/README.md");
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

/// A sibling of `fleets/` sharing its name as a prefix is not under it.
#[test]
fn a_prefix_sibling_of_the_fleets_root_is_not_granted() {
    let (_t, root, _) = mur_home_with_fleet_asset();
    let home = root.join("agents/me");
    let sibling = root.join("fleets-private/x.md");
    std::fs::create_dir_all(sibling.parent().unwrap()).unwrap();
    std::fs::write(&sibling, "x").unwrap();
    let fs = for_file_tools(FilesystemEntitlement::default(), &home);

    assert_eq!(
        decide_read(&fs, &sibling, &chain_for(&home)),
        Err((ReadRefusal::NoGrant, ""))
    );
}

/// An explicit deny still wins over the implicit fleets grant.
#[test]
fn a_deny_root_overrides_the_fleets_grant() {
    let (_t, root, asset) = mur_home_with_fleet_asset();
    let home = root.join("agents/me");
    let denied = FilesystemEntitlement {
        deny: vec![asset.parent().unwrap().to_string_lossy().into_owned()],
        ..FilesystemEntitlement::default()
    };
    let fs = for_file_tools(denied, &home);

    assert_eq!(
        decide_read(&fs, &asset, &chain_for(&home)),
        Err((ReadRefusal::DenyList, ""))
    );
}

/// A symlink the agent may write through (its scratch dir) that lands in a
/// fleet is judged by where it lands: still refused.
#[cfg(unix)]
#[test]
fn a_symlink_into_a_fleet_does_not_launder_a_write() {
    let (_t, root, asset) = mur_home_with_fleet_asset();
    let home = root.join("agents/me");
    let fs = for_file_tools(FilesystemEntitlement::default(), &home);
    let scratch = crate::agent_paths::agent_scratch_dir(&home).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    let link = scratch.join("fleet-link");
    std::os::unix::fs::symlink(asset.parent().unwrap(), &link).unwrap();

    let through = std::fs::canonicalize(link.join("README.md")).unwrap();
    assert_eq!(through, asset);
    assert!(check_write_entitlement(TEST_AGENT, &fs, &through, &chain_for(&home)).is_err());
}
