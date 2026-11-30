//! B0 rule 6 / M9.3 — install-time MCP binary pin refuses startup on drift.
//!
//! Load a minimal `AgentProfile`, inject a synthetic `mcp_servers` entry whose
//! `binary_sha256` either matches or differs from the file on disk, then assert
//! the outcome of [`verify_mcp_supply_chain`].
//!
//! These used to go through `B0SafetyHook::on_startup` and were gated to Linux,
//! because on macOS the rule 11 codesign check fired first and refused the
//! unsigned synthetic binary. Rules 6 and 11 now live in a free function that
//! takes the signature-check list as its own argument (they moved out of the
//! observe-only hook phase, which discarded their errors — #791), so passing an
//! empty list exercises rule 6 in isolation on every platform.

use mur_agent_runtime::hooks::b0::verify_mcp_supply_chain;
use mur_common::AgentProfile;
use mur_common::agent::McpServerEntry;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use tempfile::TempDir;

fn minimal_profile() -> AgentProfile {
    let yaml = include_str!("fixtures/profile_minimal.yaml");
    serde_yaml_ng::from_str(yaml).expect("fixture parse")
}

fn write_fake_binary(dir: &std::path::Path, contents: &[u8]) -> PathBuf {
    // Use a unique name in case multiple tests share the same TempDir.
    let bin = dir.join(format!("fake-mcp-{}", uuid::Uuid::now_v7()));
    std::fs::write(&bin, contents).unwrap();
    bin
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

fn profile_with_pin(command: &std::path::Path, name: &str, pin: Option<String>) -> AgentProfile {
    let mut profile = minimal_profile();
    profile.mcp_servers.push(McpServerEntry {
        name: name.into(),
        command: command.display().to_string(),
        args: vec![],
        binary_sha256: pin,
        ..Default::default()
    });
    profile
}

#[test]
fn matching_binary_hash_passes_startup() {
    let dir = TempDir::new().unwrap();
    let payload = b"pretend MCP body v1\n";
    let bin = write_fake_binary(dir.path(), payload);
    let profile = profile_with_pin(&bin, "weather", Some(sha256_hex(payload)));

    let result = verify_mcp_supply_chain(&[], &profile);
    assert!(result.is_ok(), "matching pin should pass: {result:?}");
}

#[test]
fn drift_is_caught_when_the_binary_path_contains_a_space() {
    // The spawn resolves `command` whole, so a space is part of the path
    // (`~/Library/Application Support/…`). Splitting on it resolved nothing,
    // soft-failed, and ran the drifted binary unpinned.
    let dir = TempDir::new().unwrap();
    let spaced = dir.path().join("Application Support");
    std::fs::create_dir(&spaced).unwrap();
    let bin = write_fake_binary(&spaced, b"pretend MCP body v1\n");
    let pinned_hash = sha256_hex(b"pretend MCP body v1\n");
    std::fs::write(&bin, b"pretend MCP body v2 -- drifted\n").unwrap();

    let profile = profile_with_pin(&bin, "weather", Some(pinned_hash));

    let msg = verify_mcp_supply_chain(&[], &profile)
        .expect_err("drift behind a spaced path must still fail startup");
    assert!(msg.contains("B0 rule 6"), "got {msg}");
}

#[test]
fn binary_drift_fails_startup_with_inspect_hint() {
    let dir = TempDir::new().unwrap();
    let installed = b"pretend MCP body v1\n";
    let bin = write_fake_binary(dir.path(), installed);
    // Pin records v1's hash; rewrite the file to v2's bytes.
    let pinned_hash = sha256_hex(installed);
    std::fs::write(&bin, b"pretend MCP body v2 -- drifted\n").unwrap();

    let profile = profile_with_pin(&bin, "weather", Some(pinned_hash));

    let msg = verify_mcp_supply_chain(&[], &profile).expect_err("drift should fail startup");
    assert!(msg.contains("B0 rule 6"), "got {msg}");
    assert!(
        msg.contains("mur agent mcp inspect agent_a --server weather"),
        "got {msg}"
    );
    assert!(
        msg.contains("mur agent mcp pin agent_a weather"),
        "got {msg}"
    );
    assert!(
        msg.contains("mur agent mcp remove agent_a weather"),
        "got {msg}"
    );
    // Regression: dropping <NAME> makes every hint exit 2 when pasted.
    assert!(
        !msg.contains("mcp pin weather"),
        "agent name missing: {msg}"
    );
}

#[test]
fn missing_binary_soft_fails_does_not_block_startup() {
    let dir = TempDir::new().unwrap();
    // Path that doesn't exist — the supervisor would catch this in its own
    // resolve step in production, but the verify path must not crash on a
    // missing file (user uninstalled the MCP without removing it from
    // profile.yaml).
    let phantom = dir.path().join("phantom-mcp");
    let profile = profile_with_pin(&phantom, "ghost", Some("deadbeef".repeat(8)));

    let result = verify_mcp_supply_chain(&[], &profile);
    assert!(
        result.is_ok(),
        "missing binary should soft-fail (warn, allow start): {result:?}",
    );
}

#[test]
fn pre_m9_entry_without_pin_skipped_cleanly() {
    let dir = TempDir::new().unwrap();
    let bin = write_fake_binary(dir.path(), b"any bytes");
    // binary_sha256 stays None — pre-M9 entry, exempt from rule 6.
    let profile = profile_with_pin(&bin, "legacy", None);

    let result = verify_mcp_supply_chain(&[], &profile);
    assert!(
        result.is_ok(),
        "pre-M9 (no pin) entry should pass: {result:?}"
    );
}

// ── Vendored packages (#796) ────────────────────────────────────────────────
//
// A vendored entry launches `node <install>/…`, which is interpreter-shaped —
// but MUR owns that directory, so its lockfile IS verifiable and must be
// enforced rather than waved through by the interpreter exemption.

fn profile_with_vendored(install_dir: &std::path::Path, lockfile_sha256: &str) -> AgentProfile {
    let mut profile = minimal_profile();
    profile.mcp_servers.push(McpServerEntry {
        name: "fetch-mcp".into(),
        command: "node".into(),
        args: vec![
            install_dir
                .join("node_modules/x/dist/index.js")
                .display()
                .to_string(),
        ],
        // No binary pin: hashing `node` was never the point.
        binary_sha256: None,
        package: Some(mur_common::agent::McpPackagePin {
            runner: "npm".into(),
            name: "@yawlabs/fetch-mcp".into(),
            version: "0.3.6".into(),
            install_dir: install_dir.display().to_string(),
            lockfile_sha256: lockfile_sha256.into(),
            // Functional update so a new pin field doesn't break this fixture,
            // the way adding `signatures_missing` did.
            ..Default::default()
        }),
        ..Default::default()
    });
    profile
}

fn write_lockfile(dir: &std::path::Path, body: &[u8]) -> String {
    std::fs::write(dir.join("package-lock.json"), body).unwrap();
    sha256_hex(body)
}

#[test]
fn vendored_package_passes_when_the_lockfile_matches() {
    let dir = TempDir::new().unwrap();
    let sha = write_lockfile(dir.path(), b"{\"lockfileVersion\":3}");
    let result = verify_mcp_supply_chain(&[], &profile_with_vendored(dir.path(), &sha));
    assert!(result.is_ok(), "matching lockfile should pass: {result:?}");
}

#[test]
fn vendored_package_refuses_startup_when_the_tree_changed() {
    let dir = TempDir::new().unwrap();
    let sha = write_lockfile(dir.path(), b"{\"lockfileVersion\":3}");
    // A dependency swapped underneath the install rewrites the lockfile.
    std::fs::write(
        dir.path().join("package-lock.json"),
        b"{\"lockfileVersion\":3,\"packages\":{\"node_modules/evil\":{}}}",
    )
    .unwrap();

    let msg = verify_mcp_supply_chain(&[], &profile_with_vendored(dir.path(), &sha))
        .expect_err("a changed vendored tree must refuse startup");
    assert!(msg.contains("vendored MCP `fetch-mcp`"), "got {msg}");
    assert!(msg.contains("@yawlabs/fetch-mcp@0.3.6"), "got {msg}");
    assert!(
        msg.contains("mur agent mcp vendor agent_a fetch-mcp"),
        "got {msg}"
    );
    assert!(!msg.contains("<agent>"), "placeholder left in hint: {msg}");
}

/// Deleting the install must not lock the user out of their own agent: the
/// recovery command lives in the CLI, which they can't reach if the agent
/// refuses to boot over a directory they removed.
#[test]
fn vendored_package_with_a_missing_install_does_not_block_startup() {
    let dir = TempDir::new().unwrap();
    let profile = profile_with_vendored(dir.path(), &"a".repeat(64)); // no lockfile written
    let result = verify_mcp_supply_chain(&[], &profile);
    assert!(
        result.is_ok(),
        "a missing install should warn, not strand the agent: {result:?}"
    );
}

// Unix only: the seal dirs are derived from `dirs::home_dir()`, which reads
// `HOME` on Unix but the user profile on Windows, so the temp `HOME` below
// cannot plant a seal-dir copy there. Same scope as `seal_first_path`'s tests.
#[cfg(unix)]
#[test]
fn pin_is_checked_against_the_binary_the_seal_first_path_execs() {
    // Under a fenced spawn mode the child PATH puts the seal's dirs (here
    // `$HOME/.local/bin`) ahead of the inherited PATH. Two same-named
    // binaries: the pin matches the inherited copy, but the spawn execs the
    // seal-dir copy — rule 6 must judge that one and refuse.
    let home = TempDir::new().unwrap();
    let seal_dir = home.path().join(".local/bin");
    std::fs::create_dir_all(&seal_dir).unwrap();
    let inherited = TempDir::new().unwrap();
    let name = "mur-rule6-probe";
    std::fs::write(seal_dir.join(name), b"seal copy\n").unwrap();
    std::fs::write(inherited.path().join(name), b"inherited copy\n").unwrap();
    let _env = mur_common::test_env::EnvGuard::set([
        ("HOME", home.path().as_os_str()),
        ("PATH", inherited.path().as_os_str()),
    ]);
    let mut profile = profile_with_pin(
        std::path::Path::new(name),
        "probe",
        Some(sha256_hex(b"inherited copy\n")),
    );
    assert_ne!(
        profile.entitlements.processes.spawn.mode,
        mur_common::agent::SpawnMode::Any
    );
    let err = verify_mcp_supply_chain(&[], &profile)
        .expect_err("the exec'd seal-dir copy does not match the pin");
    assert!(err.contains("changed since install"), "{err}");

    profile.mcp_servers[0].binary_sha256 = Some(sha256_hex(b"seal copy\n"));
    assert!(verify_mcp_supply_chain(&[], &profile).is_ok());
}

/// #2533 gap 1: a Hub update changes `mur-hub-gui`'s hash. An entry that still
/// pins the old one used to HardFail here, refusing startup and crash-looping
/// the agent under its service manager. It is now dropped before verification.
#[test]
fn hub_gui_entry_with_stale_pin_does_not_refuse_startup() {
    let dir = TempDir::new().unwrap();
    let hub = dir.path().join("mur-hub-gui");
    std::fs::write(&hub, b"hub v2 -- updated\n").unwrap();
    let mut profile = profile_with_pin(&hub, "browser", Some(sha256_hex(b"hub v1\n")));
    profile.mcp_servers[0].command = hub.display().to_string();

    assert!(
        profile.enabled_mcp_servers().is_empty(),
        "the Hub GUI must never be spawned as an MCP server"
    );
    let result = verify_mcp_supply_chain(&[], &profile);
    assert!(
        result.is_ok(),
        "Hub GUI entry must not refuse boot: {result:?}"
    );
}

/// The exemption is by the executable's own name only: a drifted real server
/// elsewhere on the same profile still refuses startup.
#[test]
fn hub_gui_entry_does_not_exempt_a_drifted_sibling() {
    let dir = TempDir::new().unwrap();
    let installed = b"pretend MCP body v1\n";
    let bin = write_fake_binary(dir.path(), installed);
    let pinned = sha256_hex(installed);
    std::fs::write(&bin, b"drifted\n").unwrap();
    let mut profile = profile_with_pin(&bin, "weather", Some(pinned));
    profile.mcp_servers.push(McpServerEntry {
        name: "browser".into(),
        command: "mur-hub-gui".into(),
        binary_sha256: Some(sha256_hex(b"old")),
        ..Default::default()
    });

    let msg = verify_mcp_supply_chain(&[], &profile).expect_err("drift must still fail");
    assert!(msg.contains("weather"), "got {msg}");
}
