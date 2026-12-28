//! `mur agent start` — start a stopped agent.
//!
//! Three paths, in order:
//! 1. already running (live `running.lock` pid) → no-op;
//! 2. a service unit exists (launchd plist / systemd --user unit) → start it
//!    through the service manager so supervision stays with launchd/systemd;
//! 3. no unit (Hub-managed or ad-hoc agents) → spawn the per-agent runtime
//!    symlink detached, with stdout/stderr appended to the agent's logs.
//!    This is the escape hatch when the Hub isn't around to respawn its
//!    sidecar — the process runs UNSUPERVISED (no auto-restart).

use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use mur_common::LockFile;

use super::attest::verify_runtime_at;
use super::{pid_alive, resolve_bin_dir, resolve_mur_home};

/// Fill a missing launcher symlink for an agent a service unit already names.
///
/// Best-effort and quiet on failure: this is a repair, and the attestation
/// immediately after it reports anything still wrong with a better message
/// than a bin-dir error would.
fn heal_launcher(name: &str) {
    if let Ok(Some(link)) = super::stale::ensure_link(name) {
        println!(
            "created missing runtime launcher {} (the service unit names it)",
            link.display()
        );
    }
}

pub fn cmd_start(name: &str) -> Result<()> {
    start_agent(name).map(drop)
}

/// The process still coming up for `name`: the service manager's, or the
/// `direct_pid` that [`start_agent`] returned.
pub(crate) fn starting_pid(name: &str, direct_pid: Option<u32>) -> Option<u32> {
    super::restart_confirm::fresh_pid(name, direct_pid, None)
}

/// [`cmd_start`], returning the runtime's pid when it is known: the one already
/// running, or the one spawned here. `None`: a service manager started it.
pub(crate) fn start_agent(name: &str) -> Result<Option<u32>> {
    let mur_home = resolve_mur_home()?;
    let agent_home = mur_home.join("agents").join(name);
    if !agent_home.exists() {
        bail!("agent '{name}' not found under {}", mur_home.display());
    }
    // Best-effort program-deps preflight — informational only, never blocks
    // the start. A load/aggregate error is swallowed.
    let _ = (|| -> Result<()> {
        let deps = crate::cmd::deps::aggregate_agent(&mur_home, name)?;
        let report = crate::cmd::deps::doctor::build_report(&deps, &mur_home);
        if crate::cmd::deps::doctor::missing_count(&report) > 0 {
            eprintln!(
                "warning: agent '{name}' has missing program dependencies — run `mur agent doctor {name}` for details or `mur agent install-deps {name}` to install them."
            );
        }
        Ok(())
    })();

    // 1. Already running?
    let lock_path = agent_home.join("running.lock");
    if let Ok(bytes) = fs::read(&lock_path)
        && let Ok(lock) = serde_json::from_slice::<LockFile>(&bytes)
        && pid_alive(lock.pid)
    {
        println!("agent '{name}' is already running (pid {})", lock.pid);
        return Ok(Some(lock.pid));
    }

    // A start the user typed (service-manager respawns never come through here) lets
    // the runtime probe secrets an earlier start gave up on (#1980). Only after the
    // already-running check: a no-op start must not leave the attended marker for a
    // later respawn to pick up (#2369).
    super::secret::clear_pending_keychain(&agent_home);

    // Taken before the service manager is poked: a refusal can land before
    // `confirm_startup` first looks, and must still count as this start's.
    let started_ms = now_unix_ms();

    // 2. Service manager owns it?
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(started) = start_service_unit(name, &agent_home)? {
        println!("{}", started.line);
        return confirm_startup(
            name,
            &agent_home,
            &service_log_hint(name),
            started.mark.as_ref(),
            started_ms,
        )
        .map(|()| None);
    }

    // 3. No unit — detached spawn of the agent's runtime.
    //
    // `runtime_path_for` is the same resolution `direct_respawn` uses: the
    // agent's own launcher when it has one, else the canonical runtime beside
    // `mur`. Requiring the launcher here made `start` refuse for agents that
    // had been coming up perfectly well through `restart` for months — the two
    // paths disagreed about where an agent's runtime is (field report,
    // 2026-09-15). One answer, given in one place.
    let symlink = super::stale::runtime_path_for(name);
    verify_runtime_at(&symlink)?;
    let stdout = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(agent_home.join("stdout.log"))?;
    let stderr = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(agent_home.join("stderr.log"))?;
    let mut cmd = Command::new(&symlink);
    cmd.arg("start")
        .stdin(std::process::Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0); // detach from our session so it survives us
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawn {}", symlink.display()))?;
    let pid = child.id();
    // Don't report success off a successful fork: a runtime that dies one
    // second in (failed MCP admission, attestation, sandbox fail-closed)
    // otherwise still printed "started" and the only evidence landed in a log
    // nobody is told about. The lock is the runtime's own liveness claim; an
    // exit inside the window is a verdict and surfaces the log tail.
    let stderr_log = agent_home.join("stderr.log");
    let deadline = Instant::now() + CONFIRM_WINDOW;
    loop {
        if let Some(lock_pid) = live_lock_pid(&agent_home) {
            println!(
                "started '{name}' (pid {lock_pid}) — UNSUPERVISED: no auto-restart on crash or login.\nFor a persistent service run: mur agent install-service {name}"
            );
            reap_on_exit(child);
            return Ok(Some(pid));
        }
        if let Ok(Some(status)) = child.try_wait() {
            bail!(
                "agent '{name}' exited during startup ({status}).\n--- last lines of {} ---\n{}",
                stderr_log.display(),
                tail_of(&stderr_log, 4096)
            );
        }
        if Instant::now() >= deadline {
            println!(
                "launching '{name}' (pid {pid}) — not confirmed within {}s; slow starts are normal.{}\nCheck `mur agent status {name}` or `tail {}`.\nUNSUPERVISED: no auto-restart on crash or login. For a persistent service run: mur agent install-service {name}",
                CONFIRM_WINDOW.as_secs(),
                KEYCHAIN_HINT,
                stderr_log.display()
            );
            reap_on_exit(child);
            return Ok(Some(pid));
        }
        std::thread::sleep(CONFIRM_POLL);
    }
}

/// Wait for `child` in the background so its exit leaves no zombie.
///
/// `cmd_start` and `direct_respawn` also run inside murmur, which outlives the
/// agents it starts. Unreaped, a crashed agent still answers `kill(pid, 0)`, so its stale
/// `running.lock` reads as live and `mur agent start` declines to replace it
/// (#3063). In the one-shot CLI the thread just ends with the process, and
/// init adopts the agent.
pub(super) fn reap_on_exit(mut child: std::process::Child) {
    let pid = child.id();
    let reaper = std::thread::Builder::new()
        .name("agent-reaper".into())
        .spawn(move || child.wait());
    // The agent is up either way; only the later cleanup is lost.
    if let Err(e) = reaper {
        tracing::warn!(pid, error = %e, "cannot watch the started agent for exit");
    }
}

/// A service unit this start asked to run.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) struct ServiceStarted {
    /// What the CLI prints, e.g. `started 'x' via launchd (run.mur.agent.x)`.
    pub line: String,
    /// The service log's end before the kick: only what this start writes
    /// may be quoted as its failure. `None` where the log is the journal.
    pub mark: Option<super::startup_error::LogMark>,
}

/// Path 2 of `cmd_start`, shared with the override orchestrator's
/// `StartLauncher`: start the agent through its launchd / systemd unit.
/// `Ok(None)` when no unit is installed. Never waits for the runtime.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn start_service_unit(
    name: &str,
    agent_home: &std::path::Path,
) -> Result<Option<ServiceStarted>> {
    #[cfg(target_os = "macos")]
    {
        let plist = dirs::home_dir()
            .context("no home dir")?
            .join(format!("Library/LaunchAgents/run.mur.agent.{name}.plist"));
        if !plist.exists() {
            return Ok(None);
        }
        // The unit's ExecStart IS this path, so it is the one to verify —
        // no fallback here, or we would attest a binary launchd will not
        // run. A missing link is filled rather than reported: the unit is
        // already committed to it, and `mur agent create` would have
        // written exactly this.
        heal_launcher(name);
        verify_runtime_at(&resolve_bin_dir()?.join(format!("mur_agent_{name}")))?;
        // A plist from before #2015 respawns a refused start forever; the
        // reload that fixes it is only safe now, when starting anyway.
        super::service_migrate::migrate(name, agent_home)?;
        // Before kickstart: only what this start writes may be quoted.
        let mark = super::startup_error::LogMark::at_end(super::service::service_stderr_log(name));
        let label = format!("run.mur.agent.{name}");
        let uid = unsafe { libc::getuid() };
        let kick = Command::new("launchctl")
            .args(["kickstart", &format!("gui/{uid}/{label}")])
            .output()?;
        if kick.status.success() {
            return Ok(Some(ServiceStarted {
                line: format!("started '{name}' via launchd ({label})"),
                mark: Some(mark),
            }));
        }
        // Not loaded (e.g. after a manual bootout) — load brings it up
        // by itself thanks to RunAtLoad.
        let load = Command::new("launchctl")
            .args(["load", "-w"])
            .arg(&plist)
            .output()?;
        if load.status.success() {
            return Ok(Some(ServiceStarted {
                line: format!("loaded + started '{name}' via launchd ({label})"),
                mark: Some(mark),
            }));
        }
        bail!(
            "launchd refused to start '{name}': kickstart: {} / load: {}",
            String::from_utf8_lossy(&kick.stderr).trim(),
            String::from_utf8_lossy(&load.stderr).trim()
        );
    }
    #[cfg(target_os = "linux")]
    {
        let unit = dirs::config_dir()
            .context("no config dir")?
            .join(format!("systemd/user/mur-agent-{name}.service"));
        if !unit.exists() {
            return Ok(None);
        }
        // Same reasoning as the launchd leg above.
        heal_launcher(name);
        verify_runtime_at(&resolve_bin_dir()?.join(format!("mur_agent_{name}")))?;
        super::service_migrate::migrate(name, agent_home)?;
        let out = Command::new("systemctl")
            .args(["--user", "start", &format!("mur-agent-{name}.service")])
            .output()?;
        if !out.status.success() {
            bail!(
                "systemd refused to start '{name}': {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(Some(ServiceStarted {
            line: format!("started '{name}' via systemd --user"),
            mark: None,
        }))
    }
}

/// How long `mur agent start` waits for the runtime to write a live
/// `running.lock`. Long enough to catch an immediate crash, short enough not
/// to stall the CLI: heavy starts (local model load) legitimately take 60s+
/// (the install-service startup window), so elapsing this window means
/// "not confirmed yet" — never "failed".
const CONFIRM_WINDOW: Duration = Duration::from_secs(8);
const CONFIRM_POLL: Duration = Duration::from_millis(250);

/// Appended to the "not confirmed" lines. On macOS the runtime may be waiting
/// on a Keychain prompt (up to `ATTENDED_SECRET_RESOLVE_TIMEOUT`, 30 s per
/// item, in `mur-agent-runtime`), well past `CONFIRM_WINDOW`; say so, since
/// nothing else tells the user a dialog is open (#2369).
#[cfg(target_os = "macos")]
pub(crate) const KEYCHAIN_HINT: &str =
    "\nA Keychain \"allow access\" prompt may be waiting; choose Always Allow.";
#[cfg(not(target_os = "macos"))]
pub(crate) const KEYCHAIN_HINT: &str = "";

/// The pid from a live `running.lock`, if the runtime has written one and
/// that pid is still alive. Same check as cmd_start's "already running" leg.
fn live_lock_pid(agent_home: &std::path::Path) -> Option<u32> {
    let bytes = fs::read(agent_home.join("running.lock")).ok()?;
    let lock = serde_json::from_slice::<LockFile>(&bytes).ok()?;
    pid_alive(lock.pid).then_some(lock.pid)
}

/// The refusal a runtime recorded at or after `since_unix_ms`, if any. Older
/// markers belong to an earlier start and must not fail this one (#2015).
pub(crate) fn refusal_since(
    agent_home: &std::path::Path,
    since_unix_ms: u64,
) -> Option<mur_common::start_refusal::StartRefusal> {
    mur_common::start_refusal::read(agent_home).filter(|r| r.at_unix_ms >= since_unix_ms)
}

pub(crate) fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Shared post-start confirmation for the service paths (no child handle to
/// watch there): wait for a live `running.lock`, and on timeout say where to
/// look instead of guessing a verdict.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn confirm_startup(
    name: &str,
    agent_home: &std::path::Path,
    log_hint: &str,
    mark: Option<&super::startup_error::LogMark>,
    started_ms: u64,
) -> Result<()> {
    let deadline = Instant::now() + CONFIRM_WINDOW;
    loop {
        if let Some(pid) = live_lock_pid(agent_home) {
            println!("✓ '{name}' is up (pid {pid})");
            return Ok(());
        }
        // A runtime that refused to start is not coming back by itself: the
        // service unit does not respawn it (#2015). Say why and what to do.
        if let Some(r) = refusal_since(agent_home, started_ms) {
            bail!(
                "'{name}' refused to start and will not be restarted automatically:\n{}",
                r.message
            );
        }
        if Instant::now() >= deadline {
            // A fresh `Error:` is evidence, not a slow start: this start's
            // runtime died (#1979). One window usually sees one attempt
            // (launchd's ThrottleInterval is >= 10s), so claim that attempt
            // failed, not that it crash-loops; a later retry may succeed.
            if let Some(why) = mark.and_then(|m| m.report()) {
                bail!(
                    "'{name}' failed at startup (launchd will retry it; \
                     `mur agent status {name}` shows the current state):{why}"
                );
            }
            println!(
                "ℹ start not confirmed within {}s — slow starts are normal; check `mur agent status {name}` or {log_hint}{}",
                CONFIRM_WINDOW.as_secs(),
                KEYCHAIN_HINT
            );
            return Ok(());
        }
        std::thread::sleep(CONFIRM_POLL);
    }
}

#[cfg(target_os = "macos")]
fn service_log_hint(name: &str) -> String {
    format!(
        "`tail {}`",
        super::service::service_stderr_log(name).display()
    )
}

#[cfg(target_os = "linux")]
fn service_log_hint(name: &str) -> String {
    format!("`journalctl --user -u mur-agent-{name}.service`")
}

/// Last `max_bytes` of `path`, trimmed to whole lines (at most 20) — the
/// failure evidence lives at the end of an append-forever log.
///
/// Shared with `restart`'s crash-loop report: both answer "the start failed,
/// what does its log say?", and two copies would drift on the line cap.
pub(crate) fn tail_of(path: &std::path::Path, max_bytes: u64) -> String {
    let Ok(mut f) = fs::File::open(path) else {
        return "(log not readable)".into();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(max_bytes)));
    let mut raw = Vec::new();
    let _ = f.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw);
    let lines: Vec<&str> = text.lines().collect();
    let keep = lines.len().saturating_sub(20);
    lines[keep..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::{refusal_since, tail_of};
    use mur_common::{LockFile, agent::LockTransports};

    fn lock_for(name: &str, pid: u32) -> LockFile {
        LockFile {
            schema: 1,
            uuid: "0192f5a1-28ab-7111-8000-0000000000ab".into(),
            name: name.into(),
            pid,
            ppid: 1,
            started_at: chrono::Utc::now().to_rfc3339(),
            binary_version: "test".into(),
            transports: LockTransports {
                stdio: true,
                unix_socket: None,
                tcp: None,
                webhook: None,
            },
            card_digest: "sha256:x".into(),
            capabilities: vec![],
            build_sha: String::new(),
            proto_version: 0,
            sandbox: None,
            startup_override: None,
            override_rejected: None,
        }
    }

    #[test]
    fn only_a_refusal_from_this_start_counts() {
        use mur_common::start_refusal::{StartRefusal, write};
        let dir = tempfile::tempdir().unwrap();
        assert!(
            refusal_since(dir.path(), 0).is_none(),
            "no marker, no refusal"
        );
        write(
            dir.path(),
            &StartRefusal::from_line("error[entitlements_unpinned]: x", 1_000),
        )
        .unwrap();
        assert!(refusal_since(dir.path(), 1_000).is_some());
        assert!(
            refusal_since(dir.path(), 1_001).is_none(),
            "a refusal from before this start must not fail it"
        );
    }

    #[test]
    fn tail_of_returns_last_lines_only() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("stderr.log");
        let body: String = (1..=30).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&p, body).unwrap();
        let tail = tail_of(&p, 4096);
        assert!(tail.ends_with("line 30"));
        assert!(!tail.contains("line 1\n"), "must trim to the last 20 lines");
        assert_eq!(tail.lines().count(), 20);
    }

    /// Starting an agent that is already running is a no-op: it must not leave
    /// the attended marker behind, or a crash within `ATTENDED_FRESH` hands the
    /// service-manager respawn the long keychain wait (#2369).
    #[test]
    fn start_of_a_running_agent_touches_no_keychain_markers() {
        use mur_common::secret::keychain_pending::{ATTENDED_FILE, is_pending, mark};

        let tmp = tempfile::tempdir().unwrap();
        let mur_home = tmp.path();
        let mut envg = mur_common::test_env::EnvGuard::hold();
        envg.set_var("MUR_HOME", mur_home);
        let name = "already-up";
        let agent_home = mur_home.join("agents").join(name);
        std::fs::create_dir_all(&agent_home).unwrap();
        // This test process: alive for the whole test.
        let lock = lock_for(name, std::process::id());
        std::fs::write(
            agent_home.join("running.lock"),
            serde_json::to_vec(&lock).unwrap(),
        )
        .unwrap();
        mark(&agent_home, "SOME_SECRET").unwrap();

        super::cmd_start(name).unwrap();

        assert!(
            !agent_home.join(ATTENDED_FILE).exists(),
            "a no-op start must not mark the next boot as attended"
        );
        assert!(
            is_pending(&agent_home, "SOME_SECRET"),
            "a no-op start must not clear pending keychain markers"
        );
    }

    /// murmur starts agents in-process and then stays open for hours. An agent
    /// that dies meanwhile must be reaped, or `kill(pid, 0)` keeps reporting the
    /// zombie as running and `mur agent start` refuses to replace it (#3063).
    #[cfg(unix)]
    #[test]
    fn an_agent_that_dies_after_start_is_reaped_by_a_live_parent() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::time::{Duration, Instant};

        /// Stands in for the pid in the lock template; no real pid is this big.
        const PID_SLOT: u32 = u32::MAX;

        let tmp = tempfile::tempdir().unwrap();
        let name = "reap-probe-3063";
        let agent_home = tmp.path().join("agents").join(name);
        std::fs::create_dir_all(&agent_home).unwrap();
        // Beside the test binary, not in $TMPDIR: a sandboxed shell may only
        // execute files from the build dir.
        let exe = std::env::current_exe().unwrap();
        let bin = tempfile::tempdir_in(exe.parent().unwrap()).unwrap();
        let mut envg = mur_common::test_env::EnvGuard::hold();
        envg.set_var("MUR_HOME", tmp.path());
        envg.set_var(mur_common::agent_bin::BIN_DIR_ENV, bin.path());

        // A runtime that claims the lock, then exits once told to (or after
        // ~30s, so a failed test leaves nothing behind).
        let template = serde_json::to_string(&lock_for(name, PID_SLOT)).unwrap();
        std::fs::write(agent_home.join("lock.tmpl"), template).unwrap();
        let runtime = bin.path().join(mur_common::agent_bin::link_name(name));
        std::fs::write(
            &runtime,
            format!(
                "#!/bin/sh\ncd '{}' || exit 1\n\
                 sed \"s/{PID_SLOT}/$$/\" lock.tmpl > lock.new && mv lock.new running.lock\n\
                 i=0\nwhile [ ! -e die ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done\n",
                agent_home.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();

        super::cmd_start(name).unwrap();
        let pid = super::live_lock_pid(&agent_home).expect("the runtime is up");

        std::fs::write(agent_home.join("die"), "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while super::pid_alive(pid) {
            assert!(
                Instant::now() < deadline,
                "pid {pid} exited but still counts as alive: nobody reaped it"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn tail_of_missing_log_says_so() {
        assert_eq!(
            tail_of(std::path::Path::new("/nonexistent/stderr.log"), 4096),
            "(log not readable)"
        );
    }
}
