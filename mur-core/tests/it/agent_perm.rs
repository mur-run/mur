// Windows: gated — depends on `mur agent create` (unix symlink).
#![cfg(unix)]

use mur_common::AgentProfile;
use mur_common::agent::{NetworkOutboundMode, SpawnMode};
use std::process::Command;
use tempfile::TempDir;

fn mur_create(mur_home: &std::path::Path, bin_dir: &std::path::Path, name: &str) {
    let mur = env!("CARGO_BIN_EXE_mur");
    let out = Command::new(mur)
        .env("MUR_HOME", mur_home)
        .env("MUR_AGENT_BIN_DIR", bin_dir)
        .env("MUR_AGENT_RUNTIME_BIN", "/tmp/runtime-stub")
        .args(["agent", "create", name, "--no-interactive"])
        .output()
        .expect("spawn mur create");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn read_profile(mur_home: &std::path::Path, name: &str) -> AgentProfile {
    let yaml =
        std::fs::read_to_string(mur_home.join("agents").join(name).join("profile.yaml")).unwrap();
    serde_yaml_ng::from_str(&yaml).unwrap()
}

fn run(mur_home: &std::path::Path, args: &[&str]) -> std::process::Output {
    let mur = env!("CARGO_BIN_EXE_mur");
    Command::new(mur)
        .env("MUR_HOME", mur_home)
        .args(args)
        .output()
        .expect("spawn mur")
}

#[test]
fn perm_set_mode_changes_outbound_mode() {
    let mur_home = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    mur_create(mur_home.path(), bin_dir.path(), "agent_x");
    let out = run(
        mur_home.path(),
        &[
            "agent",
            "perm",
            "set-mode",
            "agent_x",
            "network.outbound",
            "unrestricted",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let p = read_profile(mur_home.path(), "agent_x");
    assert_eq!(
        p.entitlements.network.outbound.mode,
        NetworkOutboundMode::Unrestricted
    );
}

#[test]
fn perm_allow_host_without_a_terminal_refuses_and_writes_nothing() {
    // Tests run with no TTY — exactly what an agent's bash tool sees.
    let mur_home = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    mur_create(mur_home.path(), bin_dir.path(), "agent_x");
    let out = run(
        mur_home.path(),
        &["agent", "perm", "allow-host", "agent_x", "*.example.com"],
    );
    assert!(!out.status.success(), "must fail closed without --yes");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--yes"), "{stderr}");
    let p = read_profile(mur_home.path(), "agent_x");
    assert!(
        !p.entitlements
            .network
            .outbound
            .allow_hosts
            .contains(&"*.example.com".to_string())
    );
}

#[test]
fn perm_allow_host_already_present_needs_no_consent() {
    let mur_home = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    mur_create(mur_home.path(), bin_dir.path(), "agent_x");
    let args = ["agent", "perm", "allow-host", "agent_x", "*.example.com"];
    let first = run(mur_home.path(), &[&args[..], &["--yes"]].concat());
    assert!(first.status.success());
    // Re-running without --yes and without a TTY is a no-op, not an error.
    let again = run(mur_home.path(), &args);
    assert!(
        again.status.success(),
        "{}",
        String::from_utf8_lossy(&again.stderr)
    );
    assert!(String::from_utf8_lossy(&again.stdout).contains("nothing to do"));
}

#[test]
fn perm_allow_host_appends_and_list_prints() {
    let mur_home = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    mur_create(mur_home.path(), bin_dir.path(), "agent_x");
    let _ = run(
        mur_home.path(),
        &[
            "agent",
            "perm",
            "allow-host",
            "agent_x",
            "*.example.com",
            "--yes",
        ],
    );
    let p = read_profile(mur_home.path(), "agent_x");
    assert!(
        p.entitlements
            .network
            .outbound
            .allow_hosts
            .contains(&"*.example.com".to_string())
    );
    let list_out = run(mur_home.path(), &["agent", "perm", "list-hosts", "agent_x"]);
    assert!(list_out.status.success());
    let body = String::from_utf8(list_out.stdout).unwrap();
    assert!(body.contains("*.example.com"));
}

#[test]
fn perm_filesystem_and_spawn_mutators() {
    let mur_home = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    mur_create(mur_home.path(), bin_dir.path(), "agent_x");

    let _ = run(
        mur_home.path(),
        &["agent", "perm", "allow-read", "agent_x", "/var/log"],
    );
    // A grant only takes effect if the path exists when the sandbox profile is
    // sealed, so `perm` refuses paths that are missing. Use a real dir — that
    // is the contract now, not test scaffolding.
    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().to_string_lossy().into_owned();
    let _ = run(
        mur_home.path(),
        &["agent", "perm", "allow-write", "agent_x", &out],
    );
    let _ = run(
        mur_home.path(),
        &["agent", "perm", "deny-path", "agent_x", "~/.config/secret"],
    );
    let _ = run(
        mur_home.path(),
        &["agent", "perm", "allow-spawn", "agent_x", "/usr/bin/curl"],
    );

    let p = read_profile(mur_home.path(), "agent_x");
    assert!(
        p.entitlements
            .filesystem
            .read
            .contains(&"/var/log".to_string())
    );
    assert!(p.entitlements.filesystem.write.contains(&out));
    assert!(
        p.entitlements
            .filesystem
            .deny
            .contains(&"~/.config/secret".to_string())
    );
    assert!(matches!(
        p.entitlements.processes.spawn.mode,
        SpawnMode::Allowlist
    ));
    assert!(
        p.entitlements
            .processes
            .spawn
            .allowed
            .contains(&"/usr/bin/curl".to_string())
    );

    // Now deny-spawn removes it.
    let _ = run(
        mur_home.path(),
        &["agent", "perm", "deny-spawn", "agent_x", "/usr/bin/curl"],
    );
    let p = read_profile(mur_home.path(), "agent_x");
    assert!(
        !p.entitlements
            .processes
            .spawn
            .allowed
            .contains(&"/usr/bin/curl".to_string())
    );
}

#[test]
fn perm_set_limit_updates_numeric_field() {
    let mur_home = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    mur_create(mur_home.path(), bin_dir.path(), "agent_x");
    let out = run(
        mur_home.path(),
        &["agent", "perm", "set-limit", "agent_x", "memory_mb", "4096"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let p = read_profile(mur_home.path(), "agent_x");
    assert_eq!(p.entitlements.limits.memory_mb, 4096);
}

#[test]
fn perm_show_prints_entitlements() {
    let mur_home = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    mur_create(mur_home.path(), bin_dir.path(), "agent_x");
    let out = run(mur_home.path(), &["agent", "perm", "show", "agent_x"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body = String::from_utf8(out.stdout).unwrap();
    assert!(
        body.contains("network"),
        "show should print network section: {body}"
    );
    assert!(body.contains("filesystem"));
}

/// A grant on a path that does not exist is dropped when the sandbox profile is
/// sealed, so accepting it here produces the worst possible failure: `perm` says
/// OK, `restart` says applied, and the kernel still returns EPERM with nothing
/// in between explaining why. Refuse at the door instead.
#[test]
fn allow_write_refuses_a_path_that_does_not_exist() {
    let mur_home = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    mur_create(mur_home.path(), bin_dir.path(), "agent_x");

    let missing = mur_home.path().join("artifacts");
    let missing_s = missing.to_string_lossy().into_owned();

    let out = run(
        mur_home.path(),
        &["agent", "perm", "allow-write", "agent_x", &missing_s],
    );
    assert!(
        !out.status.success(),
        "should have refused; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        err.contains("does not exist") && err.contains("mkdir -p"),
        "error must say what to do, got: {err}"
    );
    assert!(
        !read_profile(mur_home.path(), "agent_x")
            .entitlements
            .filesystem
            .write
            .contains(&missing_s),
        "refused grant must not be written to the profile"
    );

    // Negative control: the identical call succeeds once the dir exists, so the
    // refusal above is about the missing path and not some unrelated failure.
    std::fs::create_dir_all(&missing).unwrap();
    let out = run(
        mur_home.path(),
        &["agent", "perm", "allow-write", "agent_x", &missing_s],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        read_profile(mur_home.path(), "agent_x")
            .entitlements
            .filesystem
            .write
            .contains(&missing_s)
    );
}

#[test]
fn allow_write_refuses_the_launch_chain_and_overbroad_roots() {
    let mur_home = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    mur_create(mur_home.path(), bin_dir.path(), "agent_x");

    let sibling = mur_home.path().join("agents/other");
    std::fs::create_dir_all(&sibling).unwrap();
    let sibling_s = sibling.to_string_lossy().into_owned();

    let out = run(
        mur_home.path(),
        &["agent", "perm", "allow-write", "agent_x", &sibling_s],
    );
    assert!(!out.status.success(), "sibling agent dir must be refused");
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        err.contains("launch chain"),
        "error must name the rule: {err}"
    );

    let out = run(
        mur_home.path(),
        &["agent", "perm", "allow-write", "agent_x", "/"],
    );
    assert!(!out.status.success(), "root must be refused");

    // Negative control: an ordinary existing dir under the same mur_home is
    // still grantable, so the refusals above are the new rules and not a
    // blanket failure.
    let ok_dir = mur_home.path().join("artifacts");
    std::fs::create_dir_all(&ok_dir).unwrap();
    let ok_s = ok_dir.to_string_lossy().into_owned();
    let out = run(
        mur_home.path(),
        &["agent", "perm", "allow-write", "agent_x", &ok_s],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// #2044: a profile reverted by hand matches the pin again, so `reseal` has
/// nothing to pin — but it must still drop the refusal marker, or the service
/// manager never starts the agent again.
#[test]
fn reseal_clears_refusal_marker_when_pin_already_matches() {
    let mur_home = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    mur_create(mur_home.path(), bin_dir.path(), "agent_r");
    let first = run(mur_home.path(), &["agent", "perm", "reseal", "agent_r"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

    let agent_home = mur_home.path().join("agents/agent_r");
    let refusal = mur_common::start_refusal::StartRefusal::from_line(
        "error[entitlements_unpinned]: changed",
        1,
    );
    mur_common::start_refusal::write(&agent_home, &refusal).unwrap();

    let out = run(mur_home.path(), &["agent", "perm", "reseal", "agent_r"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body = String::from_utf8(out.stdout).unwrap();
    assert!(body.contains("nothing to reseal"), "{body}");
    assert!(body.contains("Cleared the start refusal"), "{body}");
    assert!(
        mur_common::start_refusal::read(&agent_home).is_none(),
        "marker must be gone: {body}"
    );
}

/// Review on #2115: the layer-3 checker lives under `hitl.intent_check`, not
/// `entitlements`, so `perm show` must surface it separately — off when
/// unset, and the model plus timeout when on.
#[test]
fn perm_show_reports_the_intent_check_state() {
    let mur_home = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    mur_create(mur_home.path(), bin_dir.path(), "agent_x");

    let show = |home: &std::path::Path| {
        let out = run(home, &["agent", "perm", "show", "agent_x"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    let off = show(mur_home.path());
    assert!(off.contains("intent_check: off"), "disabled: {off}");

    let path = mur_home.path().join("agents/agent_x/profile.yaml");
    let mut p = read_profile(mur_home.path(), "agent_x");
    p.hitl.intent_check = Some(mur_common::hitl::intent::IntentCheckConfig {
        model_ref: "qwen_local".into(),
        timeout_ms: Some(1500),
    });
    std::fs::write(&path, serde_yaml_ng::to_string(&p).unwrap()).unwrap();

    let on = show(mur_home.path());
    assert!(on.contains("intent_check:"), "enabled: {on}");
    assert!(on.contains("model_ref: qwen_local"), "enabled: {on}");
    assert!(on.contains("timeout_ms: 1500"), "enabled: {on}");
    assert!(!on.contains("intent_check: off"), "enabled: {on}");
}

/// Review on #3019: spec 2026-12-06 says `perm` shows `pty: on`. The field is
/// skipped when false, so the text output must say `pty: off` on its own.
#[test]
fn perm_show_reports_the_pty_state() {
    let mur_home = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    mur_create(mur_home.path(), bin_dir.path(), "agent_x");

    let show = |args: &[&str]| {
        let out = run(mur_home.path(), args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    let off = show(&["agent", "perm", "show", "agent_x"]);
    assert!(off.lines().any(|l| l == "pty: off"), "default: {off}");

    let path = mur_home.path().join("agents/agent_x/profile.yaml");
    let mut p = read_profile(mur_home.path(), "agent_x");
    p.entitlements.processes.pty = true;
    std::fs::write(&path, serde_yaml_ng::to_string(&p).unwrap()).unwrap();

    for args in [
        &["agent", "perm", "show", "agent_x"][..],
        &["agent", "perm", "show", "agent_x", "processes"][..],
    ] {
        let on = show(args);
        assert!(
            on.lines().any(|l| l.starts_with("pty: on")),
            "granted: {on}"
        );
        assert!(!on.contains("pty: off"), "granted: {on}");
    }
    let net = show(&["agent", "perm", "show", "agent_x", "network"]);
    assert!(
        !net.contains("pty:"),
        "other sections stay unchanged: {net}"
    );
}
