// Peer pids are only readable on these two (see `peer_info`).
#![cfg(any(target_os = "linux", target_os = "macos"))]
//! #2555: a REAL member process names its socket callers from its own
//! `<MUR_HOME>/agents`, never from a second home the caller controls.
//!
//! `communication_policy.rs` unit-tests `AcceptPolicy::for_member` with a path
//! handed to it; this drives the production wiring instead. The runtime binary
//! boots under home M with `accepts_from: [friend]`. The test process is the
//! caller: it holds a running lock naming it `friend` under a second home O,
//! and one naming it `bob` under M. Only M's record may decide.
//!
//! If `serve` ever built its policy from anything but the member's own home,
//! the caller would not be named `bob` here and the first assertion fails.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};

const MEMBER: &str = "member_t";
/// Hang bound only; a cold boot binds its socket in well under a second.
/// Generous because nextest runs the workspace in parallel.
const BUDGET: Duration = Duration::from_secs(60);
/// What the socket answers when `accepts_from` refuses a connection.
const COMMUNICATION_DENIED: i64 = -32011;

fn profile(bind: &Path) -> String {
    format!(
        r##"schema: 1
id: 0192f5a1-28ab-7111-8000-0000000025b5
name: {MEMBER}
display_name: "Member T"
version: "0.1.0"
persona:
  category: research
  description: "#2555 caller-home regression member"
  traits: {{ tone: concise, risk: cautious, verbosity: low }}
sys_prompt_file: "sys_prompt.md"
model: {{ provider: ollama, name: "m", params: {{}} }}
mcp_servers: []
skills: []
transport: {{ stdio: true, socket: {{ enabled: true, bind: "unix://{}" }} }}
communication: {{ accepts_from: ["friend"], sends_to: [] }}
capabilities: ["a2a.message.send","a2a.tasks"]
entitlements:
  network:
    inbound: {{ ports: [] }}
    outbound: {{ mode: restricted, allow_hosts: [], protocols: ["tcp"], resolve_dns: {{ mode: system }} }}
  filesystem: {{ read: [], write: [], deny: [] }}
  processes: {{ spawn: {{ mode: allowlist, allowed: [] }} }}
  syscalls: {{ mode: default }}
  fail_closed_on_sandbox_error: false
  limits: {{ memory_mb: 512, file_descriptors: 1024, processes: 32 }}
notifications: {{ on_task_complete: [], on_error: [], on_shutdown: [] }}
retry:
  llm: {{ max_retries: 0, backoff: fixed, initial_delay_ms: 1000 }}
  tool: {{ max_retries: 0, backoff: fixed, initial_delay_ms: 500 }}
lifecycle: {{ restart: never, max_restarts: 0, restart_window_secs: 600, stop_timeout_secs: 5, mcp_required: false }}
created_at: "2026-12-01T00:00:00+00:00"
updated_at: "2026-12-01T00:00:00+00:00"
"##,
        bind.display()
    )
}

/// Make this test process look like a running agent called `name` in `home`.
fn register_self_as(home: &Path, name: &str) {
    let dir = home.join("agents").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let lock = json!({
        "schema": 1, "uuid": "u", "name": name, "pid": std::process::id(), "ppid": 0,
        "started_at": "t", "binary_version": "v",
        "transports": {"stdio": false, "unix_socket": null, "tcp": null, "webhook": null},
        "card_digest": "d", "capabilities": []
    });
    std::fs::write(dir.join("running.lock"), lock.to_string()).unwrap();
}

fn unregister(home: &Path, name: &str) {
    let _ = std::fs::remove_file(home.join("agents").join(name).join("running.lock"));
}

fn start_member(home: &Path) -> (Child, PathBuf) {
    let agent_home = home.join("agents").join(MEMBER);
    std::fs::create_dir_all(&agent_home).unwrap();
    let sock = agent_home.join("agent.sock");
    std::fs::write(agent_home.join("profile.yaml"), profile(&sock)).unwrap();
    std::fs::write(agent_home.join("sys_prompt.md"), "You are a test.").unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_mur-agent-runtime"))
        .env("MUR_HOME", home)
        .args(["--profile", MEMBER, "start"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        // A failed assertion must not orphan the runtime (nextest LEAK).
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    (child, sock)
}

/// One `agent/card` call on a fresh connection; `accepts_from` is decided
/// per connection, so each call re-reads the agents dir.
async fn card(child: &mut Child, sock: &Path) -> Value {
    let deadline = tokio::time::Instant::now() + BUDGET;
    let stream = loop {
        if let Ok(s) = UnixStream::connect(sock).await {
            break s;
        }
        if let Ok(Some(status)) = child.try_wait() {
            let mut log = String::new();
            let _ = child.stderr.take().unwrap().read_to_string(&mut log).await;
            panic!("member exited ({status}) before its socket came up:\n{log}");
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "socket {} never accepted within {BUDGET:?}",
            sock.display()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let (read, mut write) = stream.into_split();
    write
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"agent/card\"}\n")
        .await
        .unwrap();
    let mut lines = BufReader::new(read).lines();
    loop {
        let line = tokio::time::timeout(BUDGET, lines.next_line())
            .await
            .expect("no reply on the socket")
            .unwrap()
            .expect("socket closed before replying");
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(7)) {
            return v;
        }
    }
}

#[tokio::test]
async fn a_real_member_names_its_caller_from_its_own_home() {
    let member_home = TempDir::new().unwrap();
    let other_home = TempDir::new().unwrap();
    let (mut child, sock) = start_member(member_home.path());

    // The second home says this process is `friend`, whom the member admits.
    register_self_as(other_home.path(), "friend");

    // 1. The member's own home says `bob`: refused, and named as `bob`.
    register_self_as(member_home.path(), "bob");
    let v = card(&mut child, &sock).await;
    assert_eq!(v["error"]["code"], json!(COMMUNICATION_DENIED), "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("'bob'"),
        "named from the member's agents dir, not the caller's: {v}"
    );

    // 2. Control: the gate is live and reads M. Move the record in M to
    //    `friend` and the same process is admitted.
    unregister(member_home.path(), "bob");
    register_self_as(member_home.path(), "friend");
    let v = card(&mut child, &sock).await;
    assert!(v.get("error").is_none(), "friend in M is admitted: {v}");
    assert_eq!(v["result"]["name"], MEMBER, "{v}");

    #[cfg(unix)]
    unsafe {
        libc::kill(child.id().unwrap() as libc::pid_t, libc::SIGTERM);
    }
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
}
