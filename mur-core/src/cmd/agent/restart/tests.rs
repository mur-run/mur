use super::*;
#[cfg(unix)]
use crate::cmd::agent::pid_alive;
use mur_common::{LockFile, agent::LockTransports};
use std::fs;

fn write_lock(path: &Path, pid: u32, build_sha: &str) {
    let lock = LockFile {
        schema: 1,
        uuid: "test-uuid".to_string(),
        name: "test-agent".to_string(),
        pid,
        ppid: 1,
        started_at: "2026-01-01T00:00:00Z".to_string(),
        binary_version: "0.0.0".to_string(),
        transports: LockTransports {
            stdio: true,
            unix_socket: None,
            tcp: None,
            webhook: None,
        },
        card_digest: "abc".to_string(),
        capabilities: vec![],
        build_sha: build_sha.to_string(),
        proto_version: 1,
        sandbox: None,
        startup_override: None,
        override_rejected: None,
    };
    fs::write(path, serde_json::to_vec(&lock).unwrap()).unwrap();
}

/// The staleness baseline is resolved PER AGENT, not once globally.
///
/// Two agents on the same lock sha, whose own runtime symlinks resolve to
/// different binaries: only the one whose binary actually moved is stale.
/// The old single-string baseline could not express this — it had to call
/// both stale or neither, which is how a `--stale` run reported success
/// while restarting agents straight back onto their old binary.
#[test]
fn stale_baseline_is_resolved_per_agent() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    for name in ["keg", "devtree"] {
        let dir = home.join("agents").join(name);
        fs::create_dir_all(&dir).unwrap();
        write_lock(&dir.join("running.lock"), 1, "oldsha000000");
    }

    // 'keg' points at an upgraded binary; 'devtree' still resolves to the
    // very binary it is already running.
    let per_agent = |agent: &str| match agent {
        "keg" => "newsha111111".to_string(),
        _ => "oldsha000000".to_string(),
    };
    let targets = select_targets_with_on_disk(home, &[], false, true, &per_agent).unwrap();
    assert_eq!(targets, vec!["keg".to_string()]);

    // Negative control: with the OLD global baseline (one sha for all),
    // 'devtree' is dragged in as a false positive.
    let global = |_: &str| "newsha111111".to_string();
    let targets = select_targets_with_on_disk(home, &[], false, true, &global).unwrap();
    assert_eq!(targets, vec!["devtree".to_string(), "keg".to_string()]);
}

/// A bulk selector never looks at an agent without a `running.lock`, so
/// those names have to come out somewhere — and one with a service
/// descriptor is a different, louder problem than one you stopped.
#[test]
fn unexamined_separates_stopped_from_should_be_running() {
    let tmp = tempfile::tempdir().unwrap();
    let agents = tmp.path().join("agents");
    for name in ["live", "stopped", "supervised"] {
        fs::create_dir_all(agents.join(name)).unwrap();
        fs::write(agents.join(name).join("profile.yaml"), "name: x\n").unwrap();
    }
    write_lock(&agents.join("live").join("running.lock"), 1, "sha");
    // A non-agent directory must not be reported as a stopped agent.
    fs::create_dir_all(agents.join(".git")).unwrap();

    let (stopped, should_be_running) = unexamined(&agents, &|n| n == "supervised");
    assert_eq!(stopped, vec!["stopped".to_string()]);
    assert_eq!(should_be_running, vec!["supervised".to_string()]);
}

/// Fix 1: bare `mur agent restart` (no name, no --all, no --stale) must
/// return an error — never silently enumerate all running agents.
#[test]
fn select_targets_no_args_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let agents = home.join("agents");

    // Even with a running agent present, no-args must bail.
    let alpha_dir = agents.join("alpha");
    fs::create_dir_all(&alpha_dir).unwrap();
    write_lock(&alpha_dir.join("running.lock"), 1111, "somesha");

    let result = select_targets_with_on_disk(home, &[], false, false, &|_| "somesha".into());
    assert!(result.is_err(), "bare restart with no selector must error");
    let msg = result.unwrap_err().to_string();
    assert!(
        msg.contains("--all") || msg.contains("--stale"),
        "error message should mention --all or --stale, got: {msg}"
    );
}

/// Fix 2: `select_targets_with_on_disk` stale_only branch returns exactly
/// the agent whose build_sha differs from the injected on-disk sha.
#[test]
fn select_targets_stale_only_returns_stale_agent() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let agents = home.join("agents");

    // Agent "alpha": stale sha
    let alpha_dir = agents.join("alpha");
    fs::create_dir_all(&alpha_dir).unwrap();
    write_lock(&alpha_dir.join("running.lock"), 1111, "oldsha000000");

    // Agent "beta": up-to-date sha (matches injected on_disk)
    let beta_dir = agents.join("beta");
    fs::create_dir_all(&beta_dir).unwrap();
    write_lock(&beta_dir.join("running.lock"), 2222, "cur000000000");

    let result =
        select_targets_with_on_disk(home, &[], false, true, &|_| "cur000000000".into()).unwrap();
    assert_eq!(
        result,
        vec!["alpha"],
        "only the stale agent should be returned"
    );
}

#[test]
fn select_targets_named_not_running_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    fs::create_dir_all(home.join("agents").join("ghost")).unwrap();
    // No running.lock
    let result = select_targets(home, &["ghost"], false, false);
    assert!(result.is_err());
}

#[test]
fn select_targets_multiple_names_both_running() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let a_dir = home.join("agents").join("a");
    let b_dir = home.join("agents").join("b");
    fs::create_dir_all(&a_dir).unwrap();
    fs::create_dir_all(&b_dir).unwrap();
    write_lock(&a_dir.join("running.lock"), 1111, "shaaaaaaaaaa");
    write_lock(&b_dir.join("running.lock"), 2222, "shabbbbbbbb");

    let mut result =
        select_targets_with_on_disk(home, &["a", "b"], false, false, &|_| String::new()).unwrap();
    result.sort();
    assert_eq!(result, vec!["a", "b"]);
}

#[test]
fn select_targets_multiple_names_one_not_running_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let a_dir = home.join("agents").join("a");
    let b_dir = home.join("agents").join("b");
    fs::create_dir_all(&a_dir).unwrap();
    fs::create_dir_all(&b_dir).unwrap();
    write_lock(&a_dir.join("running.lock"), 1111, "shaaaaaaaaaa");
    // No running.lock for 'b'

    let result = select_targets_with_on_disk(home, &["a", "b"], false, false, &|_| String::new());
    assert!(
        result.is_err(),
        "must fail-closed when any name isn't running"
    );
}

#[test]
fn select_targets_names_and_all_mutually_exclusive() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    fs::create_dir_all(home.join("agents")).unwrap();

    let result = select_targets_with_on_disk(home, &["a"], true, false, &|_| String::new());
    assert!(result.is_err(), "names + --all must be rejected");
}

#[test]
fn select_targets_empty_agents_dir_returns_empty() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    fs::create_dir_all(home.join("agents")).unwrap();
    let result = select_targets(home, &[], true, false).unwrap();
    assert!(result.is_empty());
}

/// Fix 1: SIGKILL-fallback wait must be derived from stop_timeout_secs so
/// it always outlasts the runtime's cooperative drain bound.
#[test]
fn kill_wait_secs_exceeds_stop_timeout() {
    // Default: 15 s drain + 5 s grace = 20 s
    assert_eq!(kill_wait_secs(15), 20);
    // Raised: 60 s drain + 5 s grace = 65 s  (never truncated to 30)
    assert_eq!(kill_wait_secs(60), 65);
    // Grace is always exactly RESTART_KILL_GRACE_SECS
    assert_eq!(kill_wait_secs(0), RESTART_KILL_GRACE_SECS);
    // Result always strictly exceeds the drain bound
    for t in [1u64, 15, 30, 60, 120] {
        assert!(kill_wait_secs(t) > t, "kill wait must exceed drain bound");
    }
}

// ── Attestation mount tests ──────────────────────────────────────────

/// `direct_respawn` refuses to spawn when the runtime target cannot be
/// resolved (the attestation mount canonicalizes before verifying).
/// Negative control: the error comes from the attestation mount on the
/// spawn path, proving the verify call exists.
#[test]
fn direct_respawn_refuses_unresolvable_runtime() {
    let tmp = tempfile::tempdir().unwrap();
    let agent_home = tmp.path().join("agents").join("test-agent");
    std::fs::create_dir_all(&agent_home).unwrap();
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.set_var("MUR_AGENT_RUNTIME_BIN", "/nonexistent/mur_agent_nope");
    let err = direct_respawn("test-agent", &agent_home, tmp.path()).unwrap_err();
    envg.unset_var("MUR_AGENT_RUNTIME_BIN");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("resolve") && msg.contains("mur_agent_nope"),
        "expected resolution error from attestation mount, got: {msg}"
    );
}

/// `kickstart_service` (macOS path) refuses to kick when the symlink
/// points at a non-resolvable target. This is a structural test: the
/// function now returns `Result<bool>` and the `Err` variant means
/// "attestation failed — never kick."
#[test]
#[cfg(target_os = "macos")]
fn kickstart_service_refuses_unresolvable_symlink() {
    // Redirect bin_dir to a tmp dir with a broken symlink.
    let tmp = tempfile::tempdir().unwrap();
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.set_var("MUR_AGENT_BIN_DIR", tmp.path());
    // No mur_agent_test-kick symlink → canonicalize fails → Err.
    let result = kickstart_service("test-kick");
    envg.unset_var("MUR_AGENT_BIN_DIR");
    match result {
        Err(e) => {
            let msg = e.to_string();
            assert!(
                msg.contains("resolve") || msg.contains("attestation"),
                "expected attestation error, got: {msg}"
            );
        }
        Ok(false) => {} // No symlink, no service unit — the kick command just
        // wasn't found. On macOS without a loaded unit, this is
        // expected (the key assertion is that we didn't panic).
        Ok(true) => panic!("kick should not succeed without a unit loaded"),
    }
}

#[test]
fn a_restart_that_lands_on_the_same_binary_is_not_a_success() {
    // The exact shape of the reported bug: --stale picked the agent because
    // on-disk moved to `new`, but the respawn relaunched `old`.
    assert!(restart_changed_nothing("old", "new", "old"));
}

#[test]
fn restarting_an_already_current_agent_is_still_a_success() {
    // Negative control. Without this, "landed == old" alone would call every
    // ordinary restart of an up-to-date agent a failure.
    assert!(!restart_changed_nothing("same", "same", "same"));
}

#[test]
fn a_restart_that_moved_to_the_new_binary_is_a_success() {
    assert!(!restart_changed_nothing("old", "new", "new"));
}

#[test]
fn unknown_shas_never_manufacture_a_failure() {
    // We cannot tell, so we do not accuse.
    assert!(!restart_changed_nothing("unknown", "new", "unknown"));
    assert!(!restart_changed_nothing("old", "unknown", "old"));
    assert!(!restart_changed_nothing("", "new", ""));
}

// ── Output sink ──────────────────────────────────────────────────────

/// `restart_one_with` reports through the sink, never stdout: an agent that
/// is not running fails before any progress line, so the sink stays empty and
/// the error carries the reason.
#[test]
fn restart_one_with_not_running_emits_no_notes() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("agents/idle-agent")).unwrap();
    let mut launcher = CliLauncher::new("idle-agent", tmp.path(), false);
    let mut notes: Vec<String> = Vec::new();
    let mut sink = |n: RestartNote| {
        notes.push(match n {
            RestartNote::Info(l) | RestartNote::Failure(l) => l,
        })
    };
    let err = restart_one_with(
        "idle-agent",
        tmp.path(),
        "deadbeef",
        &mut launcher,
        &mut sink,
    )
    .err()
    .expect("not-running agent must error");
    assert!(format!("{err:#}").contains("is not running"));
    assert!(notes.is_empty(), "unexpected notes: {notes:?}");
}

/// A service-managed agent with no `running.lock` whose service log ends in a
/// hard `Error:` is crash-looping, not "stopped on purpose". The bulk
/// selectors cannot see it (no lock), so this is the ONLY place the real
/// reason can reach the user — `mur update --restart-agents` printed
/// "starts again at your next login" while launchd respawned a dying runtime
/// every 10 seconds.
#[test]
fn service_failure_report_surfaces_the_last_error_line() {
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("mur-agent-mur.err.log");
    fs::write(
        &log,
        "INFO starting\n\u{1b}[31mError\u{1b}[0m: B0 rule 6: MCP `browser` changed since install\nINFO bye\n",
    )
    .unwrap();

    let report = service_failure_report("mur", &log).expect("crash evidence must be reported");
    assert!(
        report.contains("B0 rule 6"),
        "must quote the runtime's own error: {report}"
    );
    assert!(
        report.contains(log.to_string_lossy().as_ref()),
        "must name the log to read: {report}"
    );
}

/// No error in the log = genuinely stopped. Do not invent a failure.
#[test]
fn service_failure_report_silent_without_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("quiet.err.log");
    fs::write(&log, "INFO started\nINFO draining\n").unwrap();
    assert!(service_failure_report("mur", &log).is_none());
    assert!(service_failure_report("mur", &tmp.path().join("missing.log")).is_none());
}

// ── Launcher seam ────────────────────────────────────────────────────

/// Stands in for signals and spawns: `start` writes the fresh lock a real
/// runtime would.
struct FakeLauncher {
    lock_path: std::path::PathBuf,
    new_pid: u32,
    new_sha: &'static str,
    calls: Vec<&'static str>,
}

impl Launcher for FakeLauncher {
    fn stop(&mut self, _old: u32, _wait: std::time::Duration) -> Result<(), StopFailed> {
        self.calls.push("stop");
        Ok(())
    }
    fn start(&mut self) -> Result<Option<u32>> {
        self.calls.push("start");
        write_lock(&self.lock_path, self.new_pid, self.new_sha);
        Ok(Some(self.new_pid))
    }
    fn kick(&mut self, _note: &mut dyn FnMut(RestartNote)) -> Result<Option<u32>> {
        self.calls.push("kick");
        Ok(None)
    }
    fn fresh_pid(&self, _old: Option<u32>) -> Option<u32> {
        None
    }
}

/// The split must not change what a plain restart says: same lines, same
/// order, as before the seam existed.
#[test]
fn restart_one_with_notes_are_unchanged_by_the_seam() {
    let tmp = tempfile::tempdir().unwrap();
    let name = "pin-agent-seam";
    let agent_home = tmp.path().join("agents").join(name);
    fs::create_dir_all(&agent_home).unwrap();
    let lock_path = agent_home.join("running.lock");
    write_lock(&lock_path, 4_000_001, "aaaaaaaa11");
    let mut launcher = FakeLauncher {
        lock_path: lock_path.clone(),
        new_pid: 4_000_002,
        new_sha: "bbbbbbbb22",
        calls: vec![],
    };
    let mut notes: Vec<(bool, String)> = Vec::new();
    let report = restart_one_with(name, tmp.path(), "bbbbbbbb22", &mut launcher, &mut |n| {
        notes.push(match n {
            RestartNote::Info(l) => (false, l),
            RestartNote::Failure(l) => (true, l),
        })
    })
    .unwrap();
    assert!(report.ok, "{}", report.detail);
    assert_eq!(launcher.calls, ["stop", "start"]);
    let profile = agent_home.join("profile.yaml");
    assert_eq!(
        notes,
        [
            (
                false,
                format!(
                    "agent '{name}': could not read stop_timeout_secs from {}; defaulting to 15s",
                    profile.display()
                )
            ),
            (
                false,
                format!("agent '{name}' has no service installed; respawning runtime directly")
            ),
            (
                false,
                format!("agent '{name}' restarted (aaaaaaaa → bbbbbbbb)")
            ),
        ]
    );
}

/// The restart path spawns its own child. A parent that outlives it (murmur)
/// must reap it, or a later crash still reads as running (#3063).
#[cfg(unix)]
#[test]
fn a_respawned_agent_leads_its_own_group_and_is_reaped_by_a_live_parent() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::{Duration, Instant};

    let tmp = tempfile::tempdir().unwrap();
    let name = "respawn-probe-3063";
    let agent_home = tmp.path().join("agents").join(name);
    fs::create_dir_all(&agent_home).unwrap();
    // Beside the test binary, not in $TMPDIR: a sandboxed shell may only
    // execute files from the build dir.
    let exe = std::env::current_exe().unwrap();
    let bin = tempfile::tempdir_in(exe.parent().unwrap()).unwrap();
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.set_var(mur_common::agent_bin::BIN_DIR_ENV, bin.path());

    // Exits once told to (or after ~30s, so a failed test leaves nothing).
    let runtime = bin.path().join(mur_common::agent_bin::link_name(name));
    fs::write(
        &runtime,
        format!(
            "#!/bin/sh\ncd '{}' || exit 1\n\
             i=0\nwhile [ ! -e die ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done\n",
            agent_home.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o755)).unwrap();

    let pid = direct_respawn(name, &agent_home, tmp.path()).unwrap();
    assert!(pid_alive(pid), "the runtime is up");
    // Its own group leader, so Ctrl-C or a closed terminal in the parent's
    // group does not take the agent down too (#3078).
    let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };

    fs::write(agent_home.join("die"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while pid_alive(pid) {
        assert!(
            Instant::now() < deadline,
            "pid {pid} exited but still counts as alive: nobody reaped it"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // Checked last so a failure still lets the probe exit.
    assert_eq!(
        pgid, pid as libc::pid_t,
        "the respawned agent is still in its parent's process group"
    );
}
