use super::*;
use crate::sandbox::SandboxPolicy;

/// A machine where the CLI has never written global limits or installed a
/// shared skill: neither directory exists when the agent starts. Both read
/// grants are existence-checked and Landlock takes no new rule after the
/// seal, so the pre-seal step has to leave both in the policy's read set, or
/// the first `mur limits --global` / `mur skill install` stays unreadable
/// until the agent restarts.
#[test]
fn stores_the_cli_creates_later_are_readable_on_a_fresh_home() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("mur");
    std::fs::create_dir_all(&agent_home).unwrap();

    ensure_read_grant_dirs(mur_home);

    let profile = mur_common::agent::AgentProfile::default_for_tests();
    let policy = SandboxPolicy::from_entitlements(&profile.entitlements, &agent_home);
    for dir in [
        mur_common::limits::global_limits_dir(mur_home),
        mur_common::skill::global_skills_root(mur_home),
    ] {
        assert!(
            policy.fs_read.contains(&dir),
            "{} must be granted on a fresh home, or it is unreadable until restart: {:?}",
            dir.display(),
            policy.fs_read
        );
    }
}

/// An sccache server left by the previous run would build in that run's sandbox
/// (#3353). The retention pass alone keeps the socket: it is recent.
#[test]
fn boot_drops_the_sccache_socket_of_the_previous_run() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("mur");
    std::fs::create_dir_all(&agent_home).unwrap();
    let scratch = crate::agent_paths::agent_scratch_dir(&agent_home).unwrap();
    crate::agent_paths::ensure_scratch_dir(&scratch).unwrap();
    let socket = scratch.join(crate::agent_paths::sccache_server::SOCKET_FILE);
    let recent = scratch.join("notes.txt");
    std::fs::write(&socket, "").unwrap();
    std::fs::write(&recent, "").unwrap();

    prune_agent_scratch(&agent_home, mur_home);

    assert!(!socket.exists());
    assert!(recent.exists());
}

/// #2533: a Hub GUI entry is never spawned, so a network policy on it must not
/// bind the egress proxy. A real server with the same policy still does, so the
/// test fails if the proxy decision stops looking at entries at all.
#[test]
fn a_hub_gui_entry_alone_does_not_bind_the_egress_proxy() {
    use mur_common::agent::{McpNetMode, McpServerEntry, McpServerNetwork};
    let restricted = || {
        Some(McpServerNetwork {
            mode: McpNetMode::Restricted,
            allow_hosts: vec!["example.com".into()],
            ..Default::default()
        })
    };
    let mut profile = mur_common::agent::AgentProfile::default_for_tests();
    profile.mcp_servers = vec![McpServerEntry {
        name: "browser".into(),
        command: "/Applications/MUR Hub/mur-hub-gui".into(),
        network: restricted(),
        ..Default::default()
    }];
    assert!(!needs_egress_proxy(&profile));

    profile.mcp_servers.push(McpServerEntry {
        name: "fetch".into(),
        command: "/opt/mcp/fetch".into(),
        network: restricted(),
        ..Default::default()
    });
    assert!(needs_egress_proxy(&profile));
}

/// #2737: the cross-agent cargo cap flocks files under `<mur_home>/locks/cargo/`
/// from inside the sealed runtime. With no write grant there, `try_acquire`'s
/// `create_dir_all` failed with EPERM and `cargo_slot` ran every build
/// unthrottled — the cap was a no-op for every sandboxed agent. The seal must
/// create the slot dir (Landlock skips absent paths) and grant exactly it,
/// not the whole `locks/` tree.
#[test]
fn cargo_slot_dir_exists_and_is_writable_after_the_seal() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mur_home = tmp.path();
    let slot_dir = crate::tools::bash_cargo_slot::slot_dir(mur_home);

    ensure_write_grant_dirs(mur_home);
    assert!(slot_dir.is_dir(), "slot dir must exist before the seal");

    let paths = extra_write_paths(mur_home);
    assert!(
        paths.contains(&slot_dir),
        "slot dir must be write-granted: {paths:?}"
    );
    assert!(
        !paths.contains(&mur_home.join("locks")),
        "grant only locks/cargo, not the whole locks/ tree: {paths:?}"
    );
}
