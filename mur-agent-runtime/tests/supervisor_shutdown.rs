use std::process::Stdio;
use tempfile::TempDir;
use tokio::process::Command;

// Unix-only: exercises SIGTERM → supervisor shutdown → lock cleanup.
// Windows has no SIGTERM equivalent; without the signal the supervisor never
// shuts down cleanly within the test timeout, leaving running.lock on disk
// and the assertions unsatisfiable.
#[cfg(unix)]
#[tokio::test]
async fn sigterm_removes_running_lock_and_flushes_telemetry() {
    // The runtime seals itself on start; from an already-sealed shell (a MUR
    // agent session) macOS refuses that nested seal, so nothing here can run.
    if mur_agent_runtime::sandbox::current_process_sealed() {
        eprintln!(
            "SKIP sigterm_removes_running_lock_and_flushes_telemetry: this process is \
             already sandboxed, so the runtime cannot apply its own seal (#1697)"
        );
        return;
    }
    let tmp = TempDir::new().unwrap();
    let agent_home = tmp.path().join("agents").join("agent_t");
    std::fs::create_dir_all(&agent_home).unwrap();
    std::fs::write(
        agent_home.join("profile.yaml"),
        include_str!("fixtures/profile_stdio.yaml"),
    )
    .unwrap();
    std::fs::write(agent_home.join("sys_prompt.md"), "You are a test.").unwrap();
    let lock_path = agent_home.join("running.lock");

    let bin = env!("CARGO_BIN_EXE_mur-agent-runtime");
    let mut child = Command::new(bin)
        .env("MUR_HOME", tmp.path())
        .env("MUR_AGENT_FORCE_ECHO", "1")
        .args(["--profile", "agent_t", "start"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();

    // Drain stderr for debugging.
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut r = tokio::io::BufReader::new(stderr);
        let _ = tokio::io::copy(&mut r, &mut buf).await;
        String::from_utf8_lossy(&buf).to_string()
    });

    // Drain stdout; signal via oneshot when we receive the agent/card response.
    let (ready_tx, mut ready_rx) = tokio::sync::mpsc::channel::<()>(1);
    let stdout_task = tokio::spawn(async move {
        let mut lines = Vec::new();
        let mut reader = tokio::io::BufReader::new(stdout);
        loop {
            let mut line = String::new();
            match tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = line.trim().to_string();
                    if trimmed.contains("\"result\"") {
                        let _ = ready_tx.try_send(());
                    }
                    lines.push(trimmed);
                }
                Err(_) => break,
            }
        }
        lines
    });

    // Send agent/card request to confirm the agent is fully booted.
    use tokio::io::AsyncWriteExt;
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"agent/card\"}\n")
        .await
        .unwrap();

    // Wait for the agent/card JSON-RPC response (skips telemetry lines).
    // The response proves the stdio transport is alive. Signal handlers are
    // installed BEFORE the transport spawns (supervisor/mod.rs step 9→10), so
    // SIGTERM will be caught.
    // On failure, surface the child's stderr: a runtime that exits during
    // startup (e.g. a fail-closed sandbox error) otherwise leaves no trace.
    let ready = tokio::time::timeout(std::time::Duration::from_secs(10), ready_rx.recv()).await;
    let failure = match ready {
        Ok(Some(())) => None,
        Ok(None) => Some("agent/card response not received before channel closed"),
        Err(_) => Some("agent/card response not received within 10s"),
    };
    if let Some(reason) = failure {
        let _ = child.start_kill();
        let stderr_output = tokio::time::timeout(std::time::Duration::from_secs(5), stderr_task)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_else(|| "<stderr unavailable>".to_string());
        panic!("{reason}\nstderr: {stderr_output}");
    }

    assert!(lock_path.exists(), "running.lock should exist while up");

    // Close stdin so serve_stdio sees EOF, avoiding pipe contention during
    // shutdown when the notification task may write to stdout.
    drop(stdin);

    #[cfg(unix)]
    unsafe {
        libc::kill(child.id().unwrap() as libc::pid_t, libc::SIGTERM);
    }

    let exit_result = tokio::time::timeout(std::time::Duration::from_secs(15), child.wait()).await;

    let stderr_output = stderr_task.await.unwrap_or_default();
    let _stdout = stdout_task.await.unwrap_or_default();

    let exit_status = exit_result.unwrap_or_else(|_| {
        let _ = child.start_kill();
        panic!(
            "child process did not exit within 15s of SIGTERM\n\
             stderr: {stderr_output}"
        );
    });

    assert!(
        !lock_path.exists(),
        "running.lock must be deleted after SIGTERM\n\
         exit status: {exit_status:?}\n\
         stderr: {stderr_output}"
    );

    // Telemetry JSONL file for today should contain a shutdown warning.
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let telem = agent_home.join("telemetry").join(format!("{today}.jsonl"));
    let body = std::fs::read_to_string(&telem).unwrap_or_default();
    assert!(
        body.contains("\"kind\":\"shutdown\""),
        "telemetry must contain shutdown event, got: {body}"
    );
}

/// Kills the child on drop, so a failed assertion never orphans a runtime.
#[cfg(unix)]
struct Reaped(std::process::Child);
#[cfg(unix)]
impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A parent that keeps the stdin pipe open must not keep the runtime alive.
///
/// `tokio::io::stdin()` reads on a blocking thread that cannot be cancelled,
/// and dropping a tokio runtime waits for its blocking threads. The process
/// used to release `running.lock` and then hang until the parent closed the
/// pipe. The test above closes stdin before the signal, so it cannot see this.
#[cfg(unix)]
#[test]
fn sigterm_exits_while_the_parent_still_holds_stdin_open() {
    use std::io::{BufRead, Write};
    use std::time::{Duration, Instant};

    /// Bounds a hang only: nextest runs the workspace in parallel.
    const BOOT_BUDGET: Duration = Duration::from_secs(60);
    /// Above the runtime's own 19 s stop budget, so only a hang reaches it.
    const EXIT_BUDGET: Duration = Duration::from_secs(25);
    const POLL: Duration = Duration::from_millis(50);

    let tmp = TempDir::new().unwrap();
    let agent_home = tmp.path().join("agents").join("agent_t");
    std::fs::create_dir_all(&agent_home).unwrap();
    // The seal is not under test. Letting it fail open keeps this running from
    // an already-sandboxed shell, where the runtime cannot apply its own.
    let profile = include_str!("fixtures/profile_stdio.yaml").replace(
        "  syscalls: { mode: default }",
        "  syscalls: { mode: default }\n  fail_closed_on_sandbox_error: false",
    );
    assert!(profile.contains("fail_closed_on_sandbox_error: false"));
    std::fs::write(agent_home.join("profile.yaml"), profile).unwrap();
    std::fs::write(agent_home.join("sys_prompt.md"), "You are a test.").unwrap();

    let stderr_path = tmp.path().join("stderr.log");
    let mut child = Reaped(
        std::process::Command::new(env!("CARGO_BIN_EXE_mur-agent-runtime"))
            .env("MUR_HOME", tmp.path())
            .env("MUR_AGENT_FORCE_ECHO", "1")
            .args(["--profile", "agent_t", "start"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&stderr_path).unwrap())
            .spawn()
            .unwrap(),
    );
    let stderr = || std::fs::read_to_string(&stderr_path).unwrap_or_default();

    // The card response proves the stdio transport is up, so its next stdin
    // read is the one left blocking when the signal lands.
    let mut stdin = child.0.stdin.take().unwrap();
    let stdout = child.0.stdout.take().unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if line.contains("\"result\"") {
                let _ = ready_tx.send(());
            }
        }
    });
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"agent/card\"}\n")
        .unwrap();
    if ready_rx.recv_timeout(BOOT_BUDGET).is_err() {
        panic!("no agent/card response\nstderr: {}", stderr());
    }

    // SAFETY: `child` is unreaped, so the pid is still ours.
    unsafe {
        libc::kill(child.0.id() as libc::pid_t, libc::SIGTERM);
    }
    let signalled = Instant::now();
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            signalled.elapsed() < EXIT_BUDGET,
            "runtime still alive {EXIT_BUDGET:?} after SIGTERM with stdin open \
             (running.lock present: {})\nstderr: {}",
            agent_home.join("running.lock").exists(),
            stderr()
        );
        std::thread::sleep(POLL);
    };
    // Held open until the process is gone; dropping it earlier hides the bug.
    drop(stdin);

    assert!(status.success(), "exit {status:?}\nstderr: {}", stderr());
    assert!(!agent_home.join("running.lock").exists());
}
