//! #2890 regression: the REAL sealed runtime must bring its Noise TCP listener
//! up under every `network.outbound.mode` that sets `net_allow_ports`
//! (`restricted`, `proxyonly`, `off` — all but `unrestricted`).
//!
//! Each of those modes makes the Landlock seal handle every `AccessNet` right
//! but grant only `ConnectTcp`, so a `bind` after the seal fails with
//! `Permission denied (os error 13)`. The fix binds the listener BEFORE the
//! seal (as #2422 did for the unix socket) and serves the bound socket after
//! it. These tests start the binary, so reverting to a post-seal bind fails
//! them.
//!
//! Skips when Landlock is unavailable; fails instead under CI (`CI` set), as
//! `linux_seal_socket_bind.rs` does.
#![cfg(target_os = "linux")]

use std::net::{SocketAddr, TcpListener as StdListener};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};

/// Hang bound only; a cold start answers in well under a second.
const BUDGET: Duration = Duration::from_secs(60);
/// The first Landlock ABI that handles `AccessNet` (TCP bind/connect).
const NET_ABI: libc::c_long = 4;
/// What `supervisor/serve.rs` logs once the pre-bound listener has been
/// adopted into tokio — i.e. after the seal, not merely after the bind.
const LISTENER_READY: &str = "TCP Noise listener at";

fn profile(port: u16, mode: &str) -> String {
    format!(
        r##"schema: 1
id: 0192f5a1-28ab-7111-8000-0000000000b5
name: agent_tcp
display_name: "Agent Tcp"
version: "0.1.0"
persona:
  category: research
  description: "#2890 tcp-bind-before-seal regression agent"
  traits: {{ tone: concise, risk: cautious, verbosity: low }}
sys_prompt_file: "sys_prompt.md"
model: {{ provider: ollama, name: "m", params: {{}} }}
mcp_servers: []
skills: []
transport: {{ stdio: true, socket: {{ enabled: false, bind: "unix:///tmp/agent_tcp.sock" }}, tcp: {{ enabled: true, bind: "127.0.0.1:{port}" }} }}
communication: {{ accepts_from: ["*"], sends_to: [] }}
capabilities: ["a2a.message.send","a2a.tasks"]
entitlements:
  network:
    inbound: {{ ports: [{port}] }}
    outbound: {{ mode: {mode}, allow_hosts: [], protocols: ["tcp"], resolve_dns: {{ mode: system }} }}
  filesystem: {{ read: [], write: [], deny: [] }}
  processes: {{ spawn: {{ mode: allowlist, allowed: [] }} }}
  syscalls: {{ mode: default }}
  limits: {{ memory_mb: 512, file_descriptors: 1024, processes: 32 }}
notifications: {{ on_task_complete: [], on_error: [], on_shutdown: [] }}
retry:
  llm: {{ max_retries: 0, backoff: fixed, initial_delay_ms: 1000 }}
  tool: {{ max_retries: 0, backoff: fixed, initial_delay_ms: 500 }}
lifecycle: {{ restart: never, max_restarts: 0, restart_window_secs: 600, stop_timeout_secs: 5, mcp_required: false }}
created_at: "2026-11-20T00:00:00+00:00"
updated_at: "2026-11-20T00:00:00+00:00"
"##
    )
}

/// The Landlock ABI version the kernel reports, or a value below 1.
fn landlock_abi() -> libc::c_long {
    const LANDLOCK_CREATE_RULESET_VERSION: libc::c_long = 1;
    // SAFETY: the documented version query — null attr, size 0, flag 1.
    unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    }
}

/// `false` = skip (local kernel without net-capable Landlock); panics under CI.
fn landlock_net_or_skip() -> bool {
    if landlock_abi() >= NET_ABI {
        return true;
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "Landlock ABI >= {NET_ABI} is not available on this CI kernel, so the #2890 test cannot run"
    );
    eprintln!("skipping: Landlock ABI >= {NET_ABI} is not active on this kernel");
    false
}

/// Port 0: the runtime's own pre-seal bind picks the port, so nothing can take
/// it between choosing and binding. The test reads the real address back from
/// the ready line.
const EPHEMERAL: u16 = 0;
/// Pinned for the child so the INFO ready line is always emitted, whatever
/// `RUST_LOG` the test process inherited — today's subscriber ignores it, but
/// one that honoured `warn` would turn the wait into a silent timeout.
const CHILD_LOG_LEVEL: &str = "info";

/// The address in a `TCP Noise listener at <addr>` line.
fn ready_addr(line: &str) -> Option<SocketAddr> {
    let (_, rest) = line.split_once(LISTENER_READY)?;
    // The subscriber may colour the line, so stop at an escape as well.
    rest.trim_start()
        .split(|c: char| c.is_whitespace() || c == '\x1b')
        .next()?
        .parse()
        .ok()
}

fn start(mur_home: &Path, port: u16, mode: &str) -> Child {
    let agent_home = mur_home.join("agents").join("agent_tcp");
    std::fs::create_dir_all(&agent_home).unwrap();
    std::fs::write(agent_home.join("profile.yaml"), profile(port, mode)).unwrap();
    std::fs::write(agent_home.join("sys_prompt.md"), "You are a test.").unwrap();
    Command::new(env!("CARGO_BIN_EXE_mur-agent-runtime"))
        .env("MUR_HOME", mur_home)
        .env("RUST_LOG", CHILD_LOG_LEVEL)
        .args(["--profile", "agent_tcp", "start"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

#[tokio::test]
async fn sealed_runtime_accepts_tcp_with_restricted_outbound() {
    assert_sealed_runtime_accepts_tcp("restricted").await;
}

#[tokio::test]
async fn sealed_runtime_accepts_tcp_with_proxyonly_outbound() {
    assert_sealed_runtime_accepts_tcp("proxyonly").await;
}

#[tokio::test]
async fn sealed_runtime_accepts_tcp_with_off_outbound() {
    assert_sealed_runtime_accepts_tcp("off").await;
}

/// Starts the sealed runtime under outbound `mode`, waits for it to report the
/// listener adopted, then connects.
///
/// A connect alone is not enough: the pre-seal `bind` already makes the kernel
/// complete handshakes, so a runtime that bound and then died in the seal or
/// in `from_std` would still be connectable for a moment. The ready line is
/// logged only after both, and the process must still be alive afterwards.
async fn assert_sealed_runtime_accepts_tcp(mode: &str) {
    if !landlock_net_or_skip() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let mut child = start(tmp.path(), EPHEMERAL, mode);

    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut seen = Vec::new();
    let ready = tokio::time::timeout(BUDGET, async {
        while let Ok(Some(line)) = lines.next_line().await {
            if line.contains(LISTENER_READY) {
                return Some(line);
            }
            seen.push(line);
        }
        // stderr closed: the runtime exited.
        None
    })
    .await;
    // Keep draining stderr for the rest of the test: an unread pipe fills up
    // (~64 KiB) and the runtime then blocks on its next log write. Drain raw
    // bytes, not lines: `next_line()` errors on invalid UTF-8, which would end
    // a line loop and leave the pipe unread again.
    let mut rest = lines.into_inner();
    tokio::spawn(async move {
        let _ = tokio::io::copy(&mut rest, &mut tokio::io::sink()).await;
    });
    let seen = seen.join("\n");
    let addr = match ready {
        Ok(Some(line)) => {
            ready_addr(&line).unwrap_or_else(|| panic!("no address in the ready line: {line}"))
        }
        Ok(None) => panic!("runtime ({mode}) exited before its TCP listener came up:\n{seen}"),
        Err(_) => panic!("runtime ({mode}) never reported its listener within {BUDGET:?}:\n{seen}"),
    };

    TcpStream::connect(addr)
        .await
        .unwrap_or_else(|e| panic!("{addr} refused after the listener was reported up: {e}"));
    assert!(
        child.try_wait().unwrap().is_none(),
        "runtime ({mode}) exited after reporting its listener:\n{seen}"
    );
}

#[tokio::test]
async fn sealed_runtime_refuses_to_start_when_the_tcp_port_is_taken() {
    if !landlock_net_or_skip() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let squatter = StdListener::bind("127.0.0.1:0").unwrap();
    let port = squatter.local_addr().unwrap().port();
    let child = start(tmp.path(), port, "restricted");
    // `wait_with_output` reads stderr while waiting, so a chatty runtime can
    // never block on a full pipe before it exits. On timeout the dropped
    // child is killed (`kill_on_drop`).
    let out = tokio::time::timeout(BUDGET, child.wait_with_output())
        .await
        .expect("runtime kept running with no TCP listener")
        .unwrap();
    assert!(!out.status.success(), "startup must fail");
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        log.contains("cannot bind the agent's TCP listener") && log.contains(&port.to_string()),
        "error must name the address:\n{log}"
    );
    drop(squatter);
}
