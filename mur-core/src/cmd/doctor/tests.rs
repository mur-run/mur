/// #1105: handed nothing dropped, this used to return a failed check with
/// an empty explanation — the blank that #1095 removed from schedules,
/// reintroduced two hours later in the fix for #1091. It was unreachable
/// only because the caller guarded it, and nothing in the signature said so.
#[test]
fn nothing_dropped_is_a_pass_with_its_reason_not_a_blank_failure() {
    for landlock in [true, false] {
        let (ok, detail) = grant_scope_verdict(&[], &[], (3, 2), landlock);
        assert!(ok, "landlock={landlock}: {detail}");
        assert!(!detail.is_empty(), "a verdict must arrive with its reason");
        assert!(detail.contains("3 write"), "{detail}");
        assert!(detail.contains("2 read"), "{detail}");
    }
}

fn pb(p: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(p)
}

/// Landlock cannot carve a grant, so the whole thing is discarded and the
/// user must narrow it.
#[test]
fn under_landlock_an_overlapping_write_grant_is_reported_as_lost() {
    let (ok, detail) = grant_scope_verdict(&[pb("/home/d/.mur")], &[], (1, 0), true);
    assert!(!ok, "{detail}");
    assert!(detail.contains("DROPPED WHOLE"), "{detail}");
    assert!(detail.contains("specific subdirectory"), "{detail}");
}

/// The bug this replaces: the same sentence fired on macOS, where the grant
/// IS installed and only the launch-chain paths inside it are re-denied.
/// Telling the user it was dropped sends them to narrow a working grant.
#[test]
fn without_landlock_the_same_grant_is_installed_and_not_called_lost() {
    let (ok, detail) = grant_scope_verdict(&[pb("/Users/d/.mur")], &[], (1, 0), false);
    assert!(ok, "an installed grant is not a failure: {detail}");
    assert!(
        !detail.contains("DROPPED WHOLE"),
        "must not claim a loss of access that did not happen: {detail}"
    );
    // Still named — the grant covers less than it reads as, on both.
    assert!(detail.contains("launch-chain path"), "{detail}");
}

/// The read half IS dropped whole everywhere, so it fails on both.
#[test]
fn a_read_overlap_fails_on_either_platform() {
    for landlock in [true, false] {
        let (ok, detail) = grant_scope_verdict(&[], &[pb("/x/.mur")], (0, 1), landlock);
        assert!(!ok, "landlock={landlock}: {detail}");
        assert!(detail.contains("DROPPED WHOLE"), "{detail}");
    }
}

use super::*;

#[test]
fn pkg_format_yields_minimal_checks() {
    let results = checks_for("pkg");
    assert!(results.iter().any(|r| r.name == "cargo"));
    assert!(!results.iter().any(|r| r.name == "node"));
}

#[test]
fn gui_format_demands_node_and_npm() {
    let results = checks_for("gui");
    assert!(results.iter().any(|r| r.name == "node"));
    assert!(results.iter().any(|r| r.name == "npm"));
    assert!(results.iter().any(|r| r.name == "tauri-cli"));
}

#[test]
fn host_target_is_detected_or_skipped() {
    let results = checks_for("all");
    let arch = results
        .iter()
        .find(|r| r.name == "host-target")
        .expect("host-target check should always run for `all`");
    assert!(matches!(
        arch.status,
        CheckStatus::Ok | CheckStatus::Skipped
    ));
}

/// `SandboxPolicy::dropped_grants` recorded this from the day the launch
/// chain landed, with a comment saying it was "recorded for the
/// runtime-doctor". Nothing ever read it. A grant whose SCOPE overlaps the
/// launch chain is dropped WHOLE — Landlock has no deny rule to carve one
/// out — so an agent could lose an entire grant and learn about it from an
/// errno.
#[test]
fn a_grant_that_swallows_the_launch_chain_is_reported() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("alice");
    std::fs::create_dir_all(&agent_home).unwrap();

    let fs = mur_common::agent::FilesystemEntitlement {
        read: vec![],
        // Contains <mur_home>/agents, which is launch-chain protected.
        write: vec![mur_home.display().to_string()],
        deny: vec![],
        no_delete: vec![],
    };
    let c = check_dropped_launch_chain_grants(&fs, &agent_home);
    // Named on every platform — the user has to know the grant is not doing
    // what it reads as.
    assert!(c.detail.contains("launch-chain path"), "{}", c.detail);
    // The verdict differs because the kernels do. Landlock cannot carve, so
    // Linux discards the grant; macOS installs it and re-denies the
    // protected paths inside it, which is not a failure and must not be
    // reported as one.
    if cfg!(target_os = "linux") {
        assert!(!c.ok, "Linux discards the grant: {}", c.detail);
        assert!(c.detail.contains("DROPPED WHOLE"), "{}", c.detail);
    } else {
        assert!(c.ok, "the grant IS installed here: {}", c.detail);
        assert!(
            !c.detail.contains("DROPPED WHOLE"),
            "must not claim a loss of access that did not happen: {}",
            c.detail
        );
    }
}

/// The read side of the same check. A read grant reaching the credential
/// store is dropped by the sandbox exactly as an overbroad write grant is,
/// and the user needs to be told — before #850 nothing reported it, and on
/// Linux nothing stopped it either.
#[test]
fn a_read_grant_that_reaches_the_credential_store_is_reported() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("alice");
    std::fs::create_dir_all(&agent_home).unwrap();
    std::fs::create_dir_all(mur_home.join("secrets")).unwrap();

    let fs = mur_common::agent::FilesystemEntitlement {
        // Contains <mur_home>/secrets.
        read: vec![mur_home.display().to_string()],
        write: vec![],
        deny: vec![],
        no_delete: vec![],
    };
    let c = check_dropped_launch_chain_grants(&fs, &agent_home);
    assert!(!c.ok, "an overbroad read grant must fail: {}", c.detail);
    assert!(c.detail.contains("read grant"), "{}", c.detail);
    assert!(c.detail.contains("DROPPED WHOLE"), "{}", c.detail);
}

/// A grant that does not reach the launch chain is installed as written,
/// and must not be reported — a check that fires on a correct setup is a
/// check people stop reading.
#[test]
fn an_ordinary_project_grant_is_not_reported() {
    let tmp = tempfile::TempDir::new().unwrap();
    let agent_home = tmp.path().join("agents").join("alice");
    std::fs::create_dir_all(&agent_home).unwrap();
    let proj = tmp.path().join("code").join("proj");
    std::fs::create_dir_all(&proj).unwrap();

    let fs = mur_common::agent::FilesystemEntitlement {
        read: vec![],
        write: vec![proj.display().to_string()],
        deny: vec![],
        no_delete: vec![],
    };
    let c = check_dropped_launch_chain_grants(&fs, &agent_home);
    assert!(c.ok, "an ordinary grant was reported: {}", c.detail);
}

/// The check that used to be `Check::new("entitlements", true, "parsed")`
/// — unconditionally true, never looking at a path. A grant the kernel
/// will drop must make it FALSE, and must name the path, because the only
/// other signal the user gets is an unrelated errno much later.
#[test]
fn entitlements_check_names_a_grant_the_kernel_will_drop() {
    let tmp = tempfile::TempDir::new().unwrap();
    let present = tmp.path().join("exists");
    std::fs::create_dir_all(&present).unwrap();
    let absent = tmp.path().join("not-there");

    let fs = mur_common::agent::FilesystemEntitlement {
        read: vec![present.display().to_string()],
        write: vec![absent.display().to_string()],
        deny: vec![],
        no_delete: vec![],
    };
    let c = check_filesystem_entitlements(&fs);

    assert!(!c.ok, "a droppable grant must fail the check: {}", c.detail);
    assert!(
        c.detail.contains("not-there"),
        "the missing path must be named: {}",
        c.detail
    );
    assert!(
        !c.detail.contains("exists"),
        "a grant that IS present must not be reported as dropped: {}",
        c.detail
    );
}

/// All grants present is the ordinary case and must stay green — and the
/// detail must say how many were actually looked at, so "ok" is not the
/// same message whether it checked five paths or none.
#[test]
fn entitlements_check_passes_when_every_granted_path_exists() {
    let tmp = tempfile::TempDir::new().unwrap();
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();

    let fs = mur_common::agent::FilesystemEntitlement {
        read: vec![a.display().to_string()],
        write: vec![b.display().to_string()],
        // A deny for a path that does not exist is fine and must be ignored.
        deny: vec![tmp.path().join("never").display().to_string()],
        no_delete: vec![],
    };
    let c = check_filesystem_entitlements(&fs);

    assert!(c.ok, "all-present grants must pass: {}", c.detail);
    assert!(
        c.detail.contains('2'),
        "the detail must say how many grants were checked: {}",
        c.detail
    );
}

/// A dangling symlink is a path the sandbox cannot grant either: the link
/// exists, its target does not. Only a FOLLOWING stat sees that, which is
/// why this check uses `metadata` and not `symlink_metadata` — and it is
/// also what `perm allow-*` uses, so both halves agree on "exists".
#[cfg(unix)]
#[test]
fn entitlements_check_catches_a_dangling_symlink() {
    let tmp = tempfile::TempDir::new().unwrap();
    let link = tmp.path().join("dangling");
    std::os::unix::fs::symlink(tmp.path().join("no-such-target"), &link).unwrap();

    let fs = mur_common::agent::FilesystemEntitlement {
        read: vec![link.display().to_string()],
        write: vec![],
        deny: vec![],
        no_delete: vec![],
    };
    let c = check_filesystem_entitlements(&fs);
    assert!(!c.ok, "a dangling symlink grant must fail: {}", c.detail);
}

#[test]
fn agent_doctor_named_checks_model_ref_and_mcp() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mur_home = tmp.path().to_path_buf();
    let agent_dir = mur_home.join("agents").join("coach");
    std::fs::create_dir_all(&agent_dir).unwrap();

    let mut profile = mur_common::AgentProfile::default_for_tests();
    profile.model_ref = Some("nonexistent_ref".into());
    std::fs::write(
        agent_dir.join("profile.yaml"),
        serde_yaml_ng::to_string(&profile).unwrap(),
    )
    .unwrap();

    // Isolate resolve_mur_home()/ModelRegistry::default_path() to the
    // temp home; empty models.yaml means "nonexistent_ref" won't resolve.
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.set_var("MUR_HOME", &mur_home);
    let report = agent_doctor(&mur_home, "coach").unwrap();
    envg.unset_var("MUR_HOME");

    assert!(
        report.iter().any(|c| c.name == "model_ref" && !c.ok),
        "expected a failing model_ref check, got: {report:?}"
    );
    // The dangling ref also fails model resolution, which at runtime
    // silently becomes an echo stub — doctor must say so.
    assert!(
        report
            .iter()
            .any(|c| c.name == "model" && !c.ok && c.detail.contains("echo stub")),
        "expected a failing model-resolution check naming the echo fallback, got: {report:?}"
    );
}

/// A spawned MCP server inherits the agent's sandbox in full, so the
/// policy is per-agent and not per-server. Doctor has to say so — it is
/// where someone lands after asking which of their servers can reach what.
/// Reported as OK, not a failure: it is a granularity limit the user
/// cannot fix, and a permanent red trains people to ignore the report.
#[test]
fn agent_doctor_states_that_policy_is_per_agent_not_per_server() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mur_home = tmp.path().to_path_buf();
    let agent_dir = mur_home.join("agents").join("scoped");
    std::fs::create_dir_all(&agent_dir).unwrap();

    let mut profile = mur_common::AgentProfile::default_for_tests();
    profile.mcp_servers.push(mur_common::agent::McpServerEntry {
        name: "media".into(),
        command: "npx".into(),
        ..Default::default()
    });
    std::fs::write(
        agent_dir.join("profile.yaml"),
        serde_yaml_ng::to_string(&profile).unwrap(),
    )
    .unwrap();

    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.set_var("MUR_HOME", &mur_home);
    let report = agent_doctor(&mur_home, "scoped").unwrap();
    envg.unset_var("MUR_HOME");

    let c = report
        .iter()
        .find(|c| c.name == "sandbox_scope")
        .expect("expected a sandbox_scope check");
    assert!(c.ok, "a granularity limit is not this agent's fault");
    assert!(
        c.detail.contains("per-agent") && c.detail.contains("narrower"),
        "must name the actual limit — shared scope, not absent scope: {}",
        c.detail
    );
}

/// No MCP servers, nothing spawned, nothing to warn about — the note must
/// not become background noise on every agent.
#[test]
fn agent_doctor_is_silent_about_scope_without_mcp_servers() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mur_home = tmp.path().to_path_buf();
    let agent_dir = mur_home.join("agents").join("bare");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let profile = mur_common::AgentProfile::default_for_tests();
    std::fs::write(
        agent_dir.join("profile.yaml"),
        serde_yaml_ng::to_string(&profile).unwrap(),
    )
    .unwrap();

    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.set_var("MUR_HOME", &mur_home);
    let report = agent_doctor(&mur_home, "bare").unwrap();
    envg.unset_var("MUR_HOME");

    assert!(report.iter().all(|c| c.name != "sandbox_scope"));
}

fn fs_with_deny(deny: &[&str]) -> mur_common::agent::FilesystemEntitlement {
    mur_common::agent::FilesystemEntitlement {
        deny: deny.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

/// #1748: an empty deny list is advisory, never a failure — the launch chain
/// hard-denies the defaults regardless — and the note says how to fix it.
#[test]
fn empty_deny_list_is_an_advisory_pass_naming_the_fix() {
    let c = check_deny_list(&fs_with_deny(&[]), "alice");
    assert_eq!(c.name, "deny_list");
    assert!(c.ok, "empty deny must not fail the doctor: {}", c.detail);
    assert!(c.detail.contains("advisory"), "{}", c.detail);
    assert!(c.detail.contains("hard deny"), "{}", c.detail);
    for d in mur_common::agent::DEFAULT_DENY_PATHS {
        assert!(
            c.detail
                .contains(&format!("mur agent perm deny-path alice {d}")),
            "missing fix for {d}: {}",
            c.detail
        );
    }
}

#[test]
fn populated_deny_list_is_a_quiet_pass() {
    let c = check_deny_list(&fs_with_deny(&["~/.ssh"]), "alice");
    assert!(c.ok);
    assert!(!c.detail.contains("advisory"), "{}", c.detail);
}

/// An agent installed before #1984 has the bare name `mur-mcp-server` in
/// `spawn.allowed`, but the runtime execs the bundled copy under
/// `$MUR_HOME/mcp-servers`, which the seal never finds by bare name — EPERM
/// and 0 tools. Doctor must flag it and print the exact absolute-path grant
/// (the seal takes a path entry literally, so a `~` form would not work).
#[cfg(unix)]
fn doctor_with_bundled_server(allowed: Vec<String>, allowed_dirs: Vec<String>) -> Vec<Check> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::TempDir::new().unwrap();
    let mur_home = tmp.path().to_path_buf();
    let bundled = mur_home.join("mcp-servers").join("mur-mcp-server");
    std::fs::create_dir_all(bundled.parent().unwrap()).unwrap();
    std::fs::write(&bundled, b"#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&bundled, std::fs::Permissions::from_mode(0o755)).unwrap();
    let agent_dir = mur_home.join("agents").join("legacy");
    std::fs::create_dir_all(&agent_dir).unwrap();

    let mut profile = mur_common::AgentProfile::default_for_tests();
    profile.mcp_servers.push(mur_common::agent::McpServerEntry {
        name: "mur-tools".into(),
        command: "mur-mcp-server".into(),
        ..Default::default()
    });
    profile.entitlements.processes.spawn.mode = mur_common::agent::SpawnMode::Allowlist;
    profile.entitlements.processes.spawn.allowed = allowed
        .into_iter()
        .map(|s| s.replace("{bundled}", &bundled.to_string_lossy()))
        .collect();
    profile.entitlements.processes.spawn.allowed_dirs = allowed_dirs;
    std::fs::write(
        agent_dir.join("profile.yaml"),
        serde_yaml_ng::to_string(&profile).unwrap(),
    )
    .unwrap();

    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.set_var("MUR_HOME", &mur_home)
        .set_var("HOME", &mur_home);
    agent_doctor(&mur_home, "legacy").unwrap()
}

#[cfg(unix)]
#[test]
fn agent_doctor_flags_a_bare_grant_for_the_bundled_mcp_server() {
    let report = doctor_with_bundled_server(vec!["mur-mcp-server".into()], vec![]);
    let c = report
        .iter()
        .find(|c| c.name == "mcp_spawn:mur-tools")
        .unwrap_or_else(|| panic!("expected an mcp_spawn check, got: {report:?}"));
    assert!(!c.ok, "the runtime will hit EPERM: {c:?}");
    assert!(
        c.detail.contains("mur agent perm allow-spawn legacy /")
            && c.detail.contains("mcp-servers/mur-mcp-server"),
        "must print the exact absolute-path fix: {}",
        c.detail
    );
    // One refusal, one ✗ row: `mcp_spawn:` owns it, so `mcp:` must not repeat it.
    let mcp = report
        .iter()
        .find(|c| c.name == "mcp:mur-tools")
        .unwrap_or_else(|| panic!("expected an mcp:mur-tools check, got: {report:?}"));
    assert!(
        mcp.ok,
        "the refusal is reported once, by mcp_spawn: {mcp:?}"
    );
}

#[cfg(unix)]
#[test]
fn agent_doctor_is_quiet_when_the_bundled_server_is_granted() {
    let report =
        doctor_with_bundled_server(vec!["mur-mcp-server".into(), "{bundled}".into()], vec![]);
    assert!(
        report.iter().all(|c| !c.name.starts_with("mcp_spawn:")),
        "a correct grant needs no line: {report:?}"
    );
}

/// The seal drops a guarded `allowed_dirs` root (`/`, home, a bare volume),
/// so it does NOT cover the bundled server — doctor must still warn.
#[cfg(unix)]
#[test]
fn agent_doctor_flags_a_guarded_dir_grant_the_seal_discards() {
    let report = doctor_with_bundled_server(vec!["mur-mcp-server".into()], vec!["/".into()]);
    assert!(
        report
            .iter()
            .any(|c| c.name == "mcp_spawn:mur-tools" && !c.ok),
        "`/` is discarded by the seal, so the spawn still fails: {report:?}"
    );
}

/// The seal expands `~` in `allowed_dirs`, so a `~`-based build-lane grant
/// covering the bundled copy is effective — doctor must stay quiet.
#[cfg(unix)]
#[test]
fn agent_doctor_honours_a_tilde_dir_grant() {
    let report =
        doctor_with_bundled_server(vec!["mur-mcp-server".into()], vec!["~/mcp-servers".into()]);
    assert!(
        report.iter().all(|c| !c.name.starts_with("mcp_spawn:")),
        "`~/mcp-servers` covers the bundled copy: {report:?}"
    );
}

/// #2147: a miscased deny rule matches nothing, so `bash` is not denied.
/// Doctor must fail the check, name the real spelling, and say it is not in
/// effect; a correctly spelled rule passes.
#[test]
fn a_miscased_deny_rule_is_reported_as_not_in_effect() {
    use mur_common::agent::{ToolPolicy, ToolRule};
    let rule = |pattern: &str, policy| ToolRule {
        pattern: pattern.into(),
        policy,
        risk: None,
        bypass_builtin_tier_floor: Default::default(),
    };
    let mut profile = mur_common::AgentProfile::default_for_tests();
    profile.entitlements.tools = vec![
        rule("Bash", ToolPolicy::Deny),
        rule("Write_file", ToolPolicy::Allow),
    ];
    let c = super::check_tool_rule_case(&profile);
    assert!(!c.ok);
    assert!(c.detail.contains("did you mean `bash`"), "{}", c.detail);
    assert!(c.detail.contains("NOT IN EFFECT"), "{}", c.detail);
    assert!(
        c.detail.contains("did you mean `write_file`"),
        "{}",
        c.detail
    );

    profile.entitlements.tools = vec![rule("bash", ToolPolicy::Deny)];
    assert!(super::check_tool_rule_case(&profile).ok);
}

// ---- #2715: spawn.allowed entries the seal drops -------------------------

/// Agent `spawny` under a temp MUR home with the given spawn allowlist and MCP
/// servers (`name`, `command`). Returns the doctor report and the temp dir so
/// callers can place files (lock, binaries) before or after.
#[cfg(unix)]
fn doctor_spawn(
    allowed: Vec<String>,
    servers: Vec<(&str, String)>,
    lock_dropped: Option<Vec<mur_common::agent::DroppedGrant>>,
) -> Vec<Check> {
    let tmp = tempfile::TempDir::new().unwrap();
    let mur_home = tmp.path().to_path_buf();
    let agent_dir = mur_home.join("agents").join("spawny");
    std::fs::create_dir_all(&agent_dir).unwrap();

    let mut profile = mur_common::AgentProfile::default_for_tests();
    profile.entitlements.processes.spawn.mode = mur_common::agent::SpawnMode::Allowlist;
    profile.entitlements.processes.spawn.allowed = allowed;
    for (name, command) in servers {
        profile.mcp_servers.push(mur_common::agent::McpServerEntry {
            name: name.into(),
            command,
            ..Default::default()
        });
    }
    std::fs::write(
        agent_dir.join("profile.yaml"),
        serde_yaml_ng::to_string(&profile).unwrap(),
    )
    .unwrap();

    if let Some(dropped) = lock_dropped {
        let lock = serde_json::json!({
            "schema": 1, "uuid": "u", "name": "spawny",
            "pid": std::process::id(), "ppid": 1,
            "started_at": "2026-01-01T00:00:00Z", "binary_version": "t",
            "transports": {"stdio": false},
            "card_digest": "sha256:x", "capabilities": [],
            "sandbox": {
                "enforcing": true, "mode": "test", "granted_digest": "d",
                "dropped": dropped,
            },
        });
        std::fs::write(
            agent_dir.join("running.lock"),
            serde_json::to_vec(&lock).unwrap(),
        )
        .unwrap();
    }

    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.set_var("MUR_HOME", &mur_home)
        .set_var("HOME", &mur_home);
    agent_doctor(&mur_home, "spawny").unwrap()
}

#[cfg(unix)]
fn spawn_row(report: &[Check]) -> &Check {
    report
        .iter()
        .find(|c| c.name == "spawn")
        .unwrap_or_else(|| panic!("expected a spawn row, got: {report:?}"))
}

/// Acceptance 1: a bare name the search dirs do not hold is a ✗ row naming
/// the entry and a fix command.
#[cfg(unix)]
#[test]
fn an_unresolvable_bare_spawn_entry_fails_naming_entry_and_fix() {
    let entry = "mur-2715-no-such-binary";
    let report = doctor_spawn(vec![entry.into()], vec![], None);
    let c = spawn_row(&report);
    assert!(!c.ok, "a dropped entry must fail: {c:?}");
    assert!(
        c.detail.contains(entry),
        "must name the entry: {}",
        c.detail
    );
    assert!(
        c.detail
            .contains(&format!("mur agent perm deny-spawn spawny {entry}")),
        "must print a fix command: {}",
        c.detail
    );
}

/// Acceptance 2: the running agent's own record of a drop is reported even
/// when the entry resolves today.
#[cfg(unix)]
#[test]
fn a_spawn_drop_recorded_in_running_lock_is_reported() {
    let dropped = vec![mur_common::agent::DroppedGrant {
        path: "agent-browser".into(),
        verb: "spawn".into(),
        reason: "no executable of that name in the search dirs".into(),
    }];
    let report = doctor_spawn(vec!["sh".into()], vec![], Some(dropped));
    let c = spawn_row(&report);
    assert!(
        !c.ok,
        "the kernel enforced a drop; doctor must agree: {c:?}"
    );
    assert!(
        c.detail.contains("agent-browser") && c.detail.contains("last start"),
        "{}",
        c.detail
    );
}

/// A non-spawn drop in the lock (filesystem) is not this row's business.
#[cfg(unix)]
#[test]
fn a_filesystem_drop_in_running_lock_does_not_fail_the_spawn_row() {
    let dropped = vec![mur_common::agent::DroppedGrant {
        path: "/nope".into(),
        verb: "write".into(),
        reason: "missing".into(),
    }];
    let report = doctor_spawn(vec!["sh".into()], vec![], Some(dropped));
    assert!(spawn_row(&report).ok, "{report:?}");
}

/// Acceptance 3: an MCP server whose binary exists but sits outside every
/// exec grant is not ✓.
#[cfg(unix)]
#[test]
fn an_mcp_server_the_seal_will_not_exec_is_not_reported_healthy() {
    use std::os::unix::fs::PermissionsExt;
    let bin_dir = tempfile::TempDir::new().unwrap();
    let bin = bin_dir.path().join("fake-mcp");
    std::fs::write(&bin, b"#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let abs = bin.to_string_lossy().into_owned();

    let report = doctor_spawn(vec![], vec![("fake", abs.clone())], None);
    let c = report
        .iter()
        .find(|c| c.name == "mcp:fake")
        .unwrap_or_else(|| panic!("expected mcp:fake, got: {report:?}"));
    assert!(!c.ok, "exists on disk but not exec'able: {c:?}");
    assert!(
        c.detail.contains("mur agent perm allow-spawn spawny"),
        "{}",
        c.detail
    );

    // Granting the exact path makes the row healthy again. Seatbelt turns a
    // `spawn.allowed` literal into a `path-literal` exec rule; Landlock under
    // `Allowlist` does not (`exec_grants()` is `fs_exec` alone outside Strict),
    // so the same grant is not an exec rule there and this half is macOS-only.
    #[cfg(target_os = "macos")]
    {
        let report = doctor_spawn(vec![abs.clone()], vec![("fake", abs)], None);
        assert!(
            report.iter().any(|c| c.name == "mcp:fake" && c.ok),
            "{report:?}"
        );
    }
}

/// Acceptance 4: when every entry resolves, one quiet ✓ row and nothing else.
#[cfg(unix)]
#[test]
fn a_fully_resolving_allowlist_is_a_single_pass_row() {
    let report = doctor_spawn(vec!["sh".into()], vec![], None);
    let rows: Vec<_> = report.iter().filter(|c| c.name == "spawn").collect();
    assert_eq!(rows.len(), 1, "{report:?}");
    assert!(rows[0].ok, "{:?}", rows[0]);
}

#[cfg(unix)]
#[test]
fn launch_matches_judges_the_written_and_the_resolved_path_alike() {
    let tmp = tempfile::TempDir::new().unwrap();
    let real_dir = tmp.path().join("real");
    std::fs::create_dir(&real_dir).unwrap();
    let real = real_dir.join("server");
    std::fs::write(&real, b"").unwrap();
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let real = std::fs::canonicalize(&real).unwrap();
    let real_dir = std::fs::canonicalize(&real_dir).unwrap();

    // Exact file grant, matched through the symlink.
    assert!(spawn_grants::launch_matches(
        &link,
        std::slice::from_ref(&real),
        &[]
    ));
    // Directory grant, matched through the symlink.
    assert!(spawn_grants::launch_matches(&link, &[], &[real_dir]));
    // Neither: a sibling path is not a prefix match.
    let other = tmp.path().join("other");
    assert!(!spawn_grants::launch_matches(
        &link,
        std::slice::from_ref(&other),
        std::slice::from_ref(&other)
    ));
}
