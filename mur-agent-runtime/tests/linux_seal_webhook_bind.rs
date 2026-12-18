//! #2927: the REAL sealed runtime must serve its C5 webhook.
//!
//! Under `restricted` outbound the Landlock seal handles every `AccessNet`
//! right but grants only `ConnectTcp`, so a post-seal `bind` fails (#2890), and
//! the secret store is unreadable post-seal (#866). #2913 moved the webhook's
//! bind before the seal and #2930 its HMAC secret read; these tests start the
//! binary, so reverting the bind fails them.
//!
//! The secret comes from an `env:` ref: CI runners have no OS keychain. The
//! environment stays readable after the seal, so these tests do NOT prove the
//! secret read's ordering; `supervisor::webhook_secret`'s unit tests cover
//! that read.
//!
//! Skips when Landlock is unavailable; fails instead under CI (`CI` set), as
//! `linux_seal_tcp_bind.rs` does.
#![cfg(target_os = "linux")]

use std::net::{SocketAddr, TcpListener as StdListener};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};

/// Hang bound only; a cold start answers in well under a second.
const BUDGET: Duration = Duration::from_secs(60);
/// The first Landlock ABI that handles `AccessNet` (TCP bind/connect).
const NET_ABI: libc::c_long = 4;
/// What `supervisor/serve.rs` logs once the pre-bound webhook listener has
/// been adopted — i.e. after the seal, not merely after the bind.
const LISTENER_READY: &str = "webhook listener at http://";
const AGENT: &str = "agent_hook";
/// The variable the profile's `hmac_secret_ref` names.
const SECRET_VAR: &str = "MUR_TEST_2927_WEBHOOK_HMAC";
const SECRET: &str = "sealed-runtime-test-secret";
/// See `linux_seal_tcp_bind.rs`: pinned so the INFO ready line is emitted.
const CHILD_LOG_LEVEL: &str = "info";
/// Port 0: the runtime's own pre-seal bind picks the port.
const EPHEMERAL: u16 = 0;

fn profile(port: u16) -> String {
    format!(
        r##"schema: 1
id: 0192f5a1-28ab-7111-8000-0000000000b6
name: {AGENT}
display_name: "Agent Hook"
version: "0.1.0"
persona:
  category: research
  description: "#2927 webhook sealed-runtime regression agent"
  traits: {{ tone: concise, risk: cautious, verbosity: low }}
sys_prompt_file: "sys_prompt.md"
model: {{ provider: ollama, name: "m", params: {{}} }}
mcp_servers: []
skills: []
transport:
  stdio: true
  socket: {{ enabled: false, bind: "unix:///tmp/{AGENT}.sock" }}
  webhook: {{ enabled: true, bind: "127.0.0.1", port: {port}, hmac_secret_ref: "env:{SECRET_VAR}" }}
communication: {{ accepts_from: ["*"], sends_to: [] }}
capabilities: ["a2a.message.send","a2a.tasks"]
entitlements:
  network:
    inbound: {{ ports: [] }}
    outbound: {{ mode: restricted, allow_hosts: [], protocols: ["tcp"], resolve_dns: {{ mode: system }} }}
  filesystem: {{ read: [], write: [], deny: [] }}
  processes: {{ spawn: {{ mode: allowlist, allowed: [] }} }}
  syscalls: {{ mode: default }}
  limits: {{ memory_mb: 512, file_descriptors: 1024, processes: 32 }}
notifications: {{ on_task_complete: [], on_error: [], on_shutdown: [] }}
retry:
  llm: {{ max_retries: 0, backoff: fixed, initial_delay_ms: 1000 }}
  tool: {{ max_retries: 0, backoff: fixed, initial_delay_ms: 500 }}
lifecycle: {{ restart: never, max_restarts: 0, restart_window_secs: 600, stop_timeout_secs: 5, mcp_required: false }}
created_at: "2026-12-18T00:00:00+00:00"
updated_at: "2026-12-18T00:00:00+00:00"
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
        "Landlock ABI >= {NET_ABI} is not available on this CI kernel, so the #2927 test cannot run"
    );
    eprintln!("skipping: Landlock ABI >= {NET_ABI} is not active on this kernel");
    false
}

/// The address in a `webhook listener at http://<addr> (slug: …)` line.
fn ready_addr(line: &str) -> Option<SocketAddr> {
    let (_, rest) = line.split_once(LISTENER_READY)?;
    // The subscriber may colour the line, so stop at an escape as well.
    rest.split(|c: char| c.is_whitespace() || c == '\x1b')
        .next()?
        .parse()
        .ok()
}

/// Starts the runtime; `secret` is what `SECRET_VAR` is set to, `None` unset.
fn start(mur_home: &Path, port: u16, secret: Option<&str>) -> Child {
    let agent_home = mur_home.join("agents").join(AGENT);
    std::fs::create_dir_all(&agent_home).unwrap();
    std::fs::write(agent_home.join("profile.yaml"), profile(port)).unwrap();
    std::fs::write(agent_home.join("sys_prompt.md"), "You are a test.").unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mur-agent-runtime"));
    cmd.env("MUR_HOME", mur_home)
        .env("RUST_LOG", CHILD_LOG_LEVEL)
        .env_remove(SECRET_VAR);
    if let Some(s) = secret {
        cmd.env(SECRET_VAR, s);
    }
    cmd.args(["--profile", AGENT, "start"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

/// One unsigned POST over a raw socket; returns the HTTP status line.
///
/// Unsigned on purpose: the 401 proves the sealed listener accepts and the
/// handler runs, while a signed body would go on into the ingest pipeline.
async fn unsigned_post_status(addr: SocketAddr) -> String {
    let body = r##"{"kind":"text","value":"#2927"}"##;
    let req = format!(
        "POST /agents/{AGENT}/webhook HTTP/1.1\r\nHost: {addr}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    // One budget over connect, write and read, so no step can hang the test.
    let resp = tokio::time::timeout(BUDGET, async {
        let mut s = TcpStream::connect(addr)
            .await
            .unwrap_or_else(|e| panic!("{addr} refused after the webhook was reported up: {e}"));
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        resp
    })
    .await
    .expect("webhook never answered");
    let resp = String::from_utf8_lossy(&resp);
    resp.lines().next().unwrap_or_default().to_string()
}

#[tokio::test]
async fn sealed_runtime_serves_the_webhook_with_restricted_outbound() {
    if !landlock_net_or_skip() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let mut child = start(tmp.path(), EPHEMERAL, Some(SECRET));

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
    // Keep draining stderr for the rest of the test (#2926): an unread pipe
    // fills and the runtime blocks on its next log write. Raw bytes, so an
    // invalid UTF-8 line cannot end the drain.
    let mut rest = lines.into_inner();
    tokio::spawn(async move {
        let _ = tokio::io::copy(&mut rest, &mut tokio::io::sink()).await;
    });
    let seen = seen.join("\n");
    let addr = match ready {
        Ok(Some(line)) => {
            ready_addr(&line).unwrap_or_else(|| panic!("no address in the ready line: {line}"))
        }
        Ok(None) => panic!("runtime exited before its webhook came up:\n{seen}"),
        Err(_) => panic!("runtime never reported its webhook within {BUDGET:?}:\n{seen}"),
    };

    let status = unsigned_post_status(addr).await;
    assert!(
        status.starts_with("HTTP/1.1 401"),
        "an unsigned POST must be refused by the handler, got `{status}`"
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "runtime exited after serving its webhook:\n{seen}"
    );
}

/// Waits for a start that must fail; returns its stderr.
async fn failed_start_log(child: Child) -> String {
    // `wait_with_output` reads stderr while waiting, so a chatty runtime can
    // never block on a full pipe before it exits. On timeout the dropped
    // child is killed (`kill_on_drop`).
    let out = tokio::time::timeout(BUDGET, child.wait_with_output())
        .await
        .expect("runtime kept running when its start should have failed")
        .unwrap();
    assert!(!out.status.success(), "startup must fail");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[tokio::test]
async fn sealed_runtime_refuses_to_start_when_the_webhook_port_is_taken() {
    if !landlock_net_or_skip() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let squatter = StdListener::bind("127.0.0.1:0").unwrap();
    let port = squatter.local_addr().unwrap().port();
    let log = failed_start_log(start(tmp.path(), port, Some(SECRET))).await;
    assert!(
        log.contains(&format!(
            "cannot bind the agent's webhook listener at 127.0.0.1:{port}"
        )),
        "error must name the address:\n{log}"
    );
    drop(squatter);
}

/// The secret is read before serving: with it absent the runtime never comes
/// up, and says which reference it could not read.
#[tokio::test]
async fn sealed_runtime_refuses_to_start_without_the_webhook_secret() {
    if !landlock_net_or_skip() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let log = failed_start_log(start(tmp.path(), EPHEMERAL, None)).await;
    assert!(
        log.contains(&format!("read webhook HMAC secret env:{SECRET_VAR}"))
            && log.contains(&format!("env var {SECRET_VAR} not set")),
        "error must name the unread reference:\n{log}"
    );
    assert!(
        !log.contains(LISTENER_READY),
        "the webhook must not serve without its secret:\n{log}"
    );
}
