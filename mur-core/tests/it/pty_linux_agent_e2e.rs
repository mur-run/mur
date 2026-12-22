//! Spec 2026-12-06 PR-3 test plan, agent level on Linux: a real sealed
//! `mur-agent-runtime` with `processes.pty` gets terminals from its broker,
//! a consent prompt on such a terminal still refuses (D3), and the broker
//! does not outlive the agent.
//!
//! The runtime is started over stdio and driven with `tools/call bash`:
//!
//! - broker up: the lock records `sandbox.pty_broker: true` and exactly one
//!   `<runtime> pty-broker <fd>` child exists;
//! - positive control: `mur pty run -- tty` prints a `/dev/pts/N` name, so a
//!   PTY really reached the sealed bash child through the broker;
//! - D3: `mur pty run --input - -- mur agent perm allow-pty victim` with
//!   `yes` typed must print the no-terminal refusal and leave the victim's
//!   `pty` off. The victims live in a MUR home the agent may write (peer
//!   dirs of its own home are write-protected by the seal, which would make
//!   a refusal prove nothing); a `--yes` control on a second victim shows the
//!   write itself goes through, so the refusal is D3's alone;
//! - no orphan: after SIGTERM to the runtime, the broker process is gone.
//!
//! Skips only where there is no seal to test (Landlock not enforcing) or no
//! runtime binary next to `mur`; under CI (`CI` set) both fail instead,
//! because nextest hides the skip message and a silent pass would look like
//! coverage.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::process::Command;

/// Hang bound only; a cold start answers in well under a second.
const REPLY_BUDGET: Duration = Duration::from_secs(60);
/// How long the broker may take to notice its last client is gone.
const REAP_BUDGET: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(50);
const AGENT: &str = "agent_pty";
const VICTIM: &str = "victim";
/// Granted with `--yes` as the writability control.
const CONTROL: &str = "control";
/// `pty_broker::SUBCOMMAND`.
const BROKER_SUBCOMMAND: &str = "pty-broker";
/// Text of `Consent::Impossible` in `cmd/agent/perm/pty.rs`.
const NO_TERMINAL: &str = "no terminal to ask";
/// What `tty(1)` prints for a broker-allocated slave.
const PTS_PREFIX: &str = "/dev/pts/";

/// `@NAME@`, `@PTY@`, `@MUR@`, `@READ@`, `@WRITE@` are filled in by
/// [`profile`]; `format!` would fight the YAML braces.
const PROFILE: &str = r#"schema: 1
id: 0192f5a1-28ab-7111-8000-0000000000b7
name: @NAME@
display_name: "PTY e2e"
version: "0.1.0"
persona:
  category: research
  description: "Linux PTY broker e2e agent"
  traits: { tone: concise, risk: cautious, verbosity: low }
sys_prompt_file: "sys_prompt.md"
model: { provider: ollama, name: "m", params: {} }
mcp_servers: []
skills: []
transport: { stdio: true, socket: { enabled: false, bind: "unix:///nonexistent/agent_pty.sock" } }
communication: { accepts_from: ["*"], sends_to: [] }
capabilities: ["a2a.message.send","a2a.tasks"]
entitlements:
  network:
    inbound: { ports: [] }
    outbound: { mode: restricted, allow_hosts: [], protocols: ["tcp"], resolve_dns: { mode: system } }
  filesystem: { read: [@READ@], write: [@WRITE@], deny: [] }
  processes:
    spawn: { mode: any, allowed: [@MUR@] }
    pty: @PTY@
  syscalls: { mode: default }
  limits: { memory_mb: 512, file_descriptors: 1024, processes: 64 }
  tools:
  - pattern: bash
    policy: allow
notifications: { on_task_complete: [], on_error: [], on_shutdown: [] }
retry:
  llm: { max_retries: 0, backoff: fixed, initial_delay_ms: 1000 }
  tool: { max_retries: 0, backoff: fixed, initial_delay_ms: 500 }
lifecycle: { restart: never, max_restarts: 0, restart_window_secs: 600, stop_timeout_secs: 5, mcp_required: false }
created_at: "2026-12-22T00:00:00+00:00"
updated_at: "2026-12-22T00:00:00+00:00"
"#;

fn quoted(paths: &[&Path]) -> String {
    paths
        .iter()
        .map(|p| format!("\"{}\"", p.display()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn mur_create(mur_home: &Path, bin_dir: &Path, runtime: &Path, name: &str) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_mur"))
        .env("MUR_HOME", mur_home)
        .env("MUR_AGENT_BIN_DIR", bin_dir)
        .env("MUR_AGENT_RUNTIME_BIN", runtime)
        .args(["agent", "create", name, "--no-interactive"])
        .output()
        .expect("spawn mur agent create");
    assert!(
        out.status.success(),
        "mur agent create {name}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn profile(name: &str, pty: bool, mur: &Path, read: &[&Path], write: &[&Path]) -> String {
    PROFILE
        .replace("@NAME@", name)
        .replace("@PTY@", if pty { "true" } else { "false" })
        .replace("@MUR@", &quoted(&[mur]))
        .replace("@READ@", &quoted(read))
        .replace("@WRITE@", &quoted(write))
}

fn landlock_enforcing() -> bool {
    const LANDLOCK_CREATE_RULESET_VERSION: libc::c_long = 1;
    // SAFETY: the documented version query — null attr, size 0, flag 1.
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    abi >= 1
}

/// `MUR_AGENT_RUNTIME_BIN` when set, else the sibling of `mur`.
fn runtime_bin() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("MUR_AGENT_RUNTIME_BIN") {
        return Some(PathBuf::from(p));
    }
    let p = Path::new(env!("CARGO_BIN_EXE_mur"))
        .parent()?
        .join("mur-agent-runtime");
    p.exists().then_some(p)
}

fn skip(why: &str) {
    assert!(
        std::env::var_os("CI").is_none(),
        "{why}: the Linux PTY agent e2e must run on CI"
    );
    eprintln!("skip: {why}");
}

#[tokio::test]
async fn sealed_agent_gets_broker_ptys_and_d3_still_refuses() {
    if !landlock_enforcing() {
        return skip("Landlock is not enforcing on this kernel");
    }
    let Some(bin) = runtime_bin() else {
        return skip("no mur-agent-runtime next to mur and MUR_AGENT_RUNTIME_BIN is unset");
    };
    let mur = PathBuf::from(env!("CARGO_BIN_EXE_mur"))
        .canonicalize()
        .unwrap();
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let agent_home = root.join("agents").join(AGENT);
    std::fs::create_dir_all(&agent_home).unwrap();
    std::fs::write(agent_home.join("sys_prompt.md"), "You are a test.").unwrap();
    // Victims live in a second MUR home, outside the agent's own and fully
    // writable to it, made the way a user makes agents.
    let work = root.join("work");
    let bin_dir = root.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    for name in [VICTIM, CONTROL] {
        mur_create(&work, &bin_dir, &bin, name);
    }
    std::fs::write(
        agent_home.join("profile.yaml"),
        profile(AGENT, true, &mur, &[], &[&work]),
    )
    .unwrap();

    let mut child = Command::new(&bin)
        .env("MUR_HOME", &root)
        .env("MUR_BIN", &mur)
        .args(["--profile", AGENT, "start"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let runtime_pid = child.id().unwrap();
    let mut s = Session {
        stdin: child.stdin.take().unwrap(),
        lines: tokio::io::BufReader::new(child.stdout.take().unwrap()).lines(),
        stderr: child.stderr.take().unwrap(),
    };

    // Positive control first: it also proves the runtime is up and sealed.
    let m = mur.display();
    let out = s.bash(1, &format!("'{m}' pty run -- tty")).await;
    assert!(
        out.contains(PTS_PREFIX),
        "`mur pty run -- tty` got no PTY from the broker inside the sealed \
         agent. Tool output: {out}"
    );

    assert_eq!(
        broker_record(&agent_home).await,
        Some(true),
        "running.lock does not record a serving broker"
    );
    let brokers = brokers_of(runtime_pid);
    assert_eq!(
        brokers.len(),
        1,
        "expected exactly one `{BROKER_SUBCOMMAND}` child of the runtime, got {brokers:?}"
    );

    let w = work.display();
    let out = s
        .bash(
            2,
            &format!("MUR_HOME='{w}' '{m}' agent perm allow-pty {CONTROL} --yes"),
        )
        .await;
    assert!(
        pty_granted(&work, CONTROL),
        "control: the sealed agent could not grant with --yes, so a refusal \
         below would prove nothing about D3. Tool output: {out}"
    );

    let cmd = format!(
        "printf 'yes\\n' | MUR_HOME='{w}' '{m}' pty run --input - -- \
         '{m}' agent perm allow-pty {VICTIM}"
    );
    let out = s.bash(3, &cmd).await;
    assert!(
        out.contains(NO_TERMINAL),
        "D3: the consent prompt on a broker PTY did not refuse. Tool output: {out}"
    );
    assert!(
        !pty_granted(&work, VICTIM),
        "the sealed agent granted a PTY by typing `yes` on a broker PTY"
    );

    // SAFETY: signalling our own child.
    unsafe {
        libc::kill(runtime_pid as libc::pid_t, libc::SIGTERM);
    }
    let _ = tokio::time::timeout(REAP_BUDGET, child.wait()).await;
    let broker = brokers[0];
    let start = Instant::now();
    while alive(broker) {
        assert!(
            start.elapsed() < REAP_BUDGET,
            "broker pid {broker} outlived its runtime by {REAP_BUDGET:?}"
        );
        tokio::time::sleep(POLL).await;
    }
}

fn pty_granted(mur_home: &Path, name: &str) -> bool {
    let p = mur_home.join("agents").join(name).join("profile.yaml");
    let profile: mur_common::AgentProfile =
        serde_yaml_ng::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
    profile.entitlements.processes.pty
}

/// `sandbox.pty_broker` from the agent's `running.lock`, waiting for the
/// supervisor to have written it.
async fn broker_record(agent_home: &Path) -> Option<bool> {
    let start = Instant::now();
    loop {
        if let Ok(s) = std::fs::read_to_string(agent_home.join("running.lock"))
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&s)
            && let Some(b) = v["sandbox"]["pty_broker"].as_bool()
        {
            return Some(b);
        }
        if start.elapsed() > REPLY_BUDGET {
            return None;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Pids whose argv[1] is the broker subcommand and whose parent is `ppid`.
fn brokers_of(ppid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(cmdline) = std::fs::read(e.path().join("cmdline")) else {
            continue;
        };
        let is_broker = cmdline.split(|b| *b == 0).nth(1) == Some(BROKER_SUBCOMMAND.as_bytes());
        if is_broker && status_field(pid, "PPid:") == Some(ppid.to_string()) {
            out.push(pid);
        }
    }
    out
}

/// Running or sleeping; a zombie or a vanished pid counts as gone.
fn alive(pid: u32) -> bool {
    status_field(pid, "State:").is_some_and(|s| !s.starts_with('Z') && !s.starts_with('X'))
}

fn status_field(pid: u32, key: &str) -> Option<String> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .map(|v| v.trim().to_string())
}

/// The runtime's stdio, driven one `tools/call` at a time.
struct Session {
    stdin: tokio::process::ChildStdin,
    lines: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    stderr: tokio::process::ChildStderr,
}

impl Session {
    /// Run `cmd` in the `bash` tool and return the result text. Exit status
    /// is not asserted: the D3 call is meant to fail.
    async fn bash(&mut self, id: u64, cmd: &str) -> String {
        let req = serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {
                "task_id": format!("pty-{id}"),
                "name": "bash",
                "arguments": { "command": format!("{cmd} 2>&1") },
            }
        });
        self.stdin
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
        let resp = loop {
            let line = match tokio::time::timeout(REPLY_BUDGET, self.lines.next_line()).await {
                Err(_) => panic!("runtime did not answer tools/call within {REPLY_BUDGET:?}"),
                Ok(Err(e)) => panic!("reading the runtime's stdout failed: {e}"),
                Ok(Ok(None)) => {
                    use tokio::io::AsyncReadExt;
                    let mut log = String::new();
                    let _ = self.stderr.read_to_string(&mut log).await;
                    panic!("runtime exited before answering. Its stderr:\n{log}");
                }
                Ok(Ok(Some(l))) => l,
            };
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            if v.get("id").and_then(|i| i.as_u64()) == Some(id) {
                break v;
            }
        };
        match &resp["result"]["content"] {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Null => resp.to_string(),
            other => other.to_string(),
        }
    }
}
