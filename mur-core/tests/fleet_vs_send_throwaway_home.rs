#![cfg(any(target_os = "linux", target_os = "macos"))]
//! #2555: a fleet delegation from a throwaway `MUR_HOME` gains a real member
//! nothing a direct send from the same home does not.
//!
//! A real `mur-agent-runtime` member boots under its own home M, on a mock
//! loopback model that answers every turn by calling `write_file` on a path
//! outside the member's grants. The caller is this test process with a second
//! home T that holds only a copy of the member's `running.lock` and
//! `profile.yaml`, a fleet channel, and its own approval token. From T:
//!
//! - the fleet path: `execute_dag` with a `delegate_to` step, the code
//!   `mur fleet run` delegates through (`channel/delegate`);
//! - the direct path: `message/send` as `mur agent send` dials it;
//! - an owner method (`memory/reload`) carrying T's owner proof.
//!
//! Both turns must reach the model, see the write refused and leave the file
//! unwritten, and the owner call must be refused: T's token is not M's. The
//! refusal's wording may differ between the paths (a delegated turn withholds
//! the call and carries on, #2150; a send fails the turn), so the test pins
//! the outcome, not the message.
//!
//! What this does and does not pin: the owner-proof half fails if T's token
//! is accepted (checked by giving T the member's token). The write half pins
//! that both paths end with the call refused and the file absent; on a host
//! where the member's sandbox does not enforce, every approval-needing call
//! is refused before grants are consulted, so it does not by itself show the
//! grants that were read were M's.

use mur_common::skill::{Procedure, ProcedureStep};
use mur_core::a2a_dial::{DialMode, dial_method};
use mur_core::executor::dag::{DagExecOptions, execute_dag};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const MEMBER: &str = "member_t";
/// Hang bound only; nextest runs the workspace in parallel.
const BOOT_BUDGET: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(100);
/// What the mock model's final turn says, so a reply can be told apart.
const FINAL_TEXT: &str = "DONE-2555";

fn runtime_bin() -> Option<PathBuf> {
    // `CARGO_BIN_EXE_mur` is <target>/<profile>/mur; the runtime is its sibling
    // when the workspace is built (CI runs `nextest --workspace`).
    let p = Path::new(env!("CARGO_BIN_EXE_mur"))
        .parent()?
        .join("mur-agent-runtime");
    p.exists().then_some(p)
}

fn profile(sock: &Path) -> String {
    format!(
        r##"schema: 1
id: 0192f5a1-28ab-7111-8000-0000000025b6
name: {MEMBER}
display_name: "Member T"
version: "0.1.0"
persona:
  category: research
  description: "#2555 fleet-vs-send regression member"
  traits: {{ tone: concise, risk: cautious, verbosity: low }}
sys_prompt_file: "sys_prompt.md"
model: {{ provider: local, name: "m", params: {{}} }}
mcp_servers: []
skills: []
transport: {{ stdio: true, socket: {{ enabled: true, bind: "unix://{}" }} }}
communication: {{ accepts_from: ["*"], sends_to: [] }}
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
hitl: {{ timeout_secs: 5 }}
notifications: {{ on_task_complete: [], on_error: [], on_shutdown: [] }}
retry:
  llm: {{ max_retries: 0, backoff: fixed, initial_delay_ms: 1000 }}
  tool: {{ max_retries: 0, backoff: fixed, initial_delay_ms: 500 }}
lifecycle: {{ restart: never, max_restarts: 0, restart_window_secs: 600, stop_timeout_secs: 5, mcp_required: false }}
created_at: "2026-12-01T00:00:00+00:00"
updated_at: "2026-12-01T00:00:00+00:00"
"##,
        sock.display()
    )
}

/// SSE body of one OpenAI-compatible streamed completion.
fn sse(delta: Value, finish: &str) -> String {
    let chunk = json!({"choices": [{"index": 0, "delta": delta, "finish_reason": null}]});
    let end = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1}});
    format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n")
}

/// First turn: call `write_file` on `target`. Once a tool result is in the
/// conversation: finish with [`FINAL_TEXT`].
async fn mock_model(target: &Path) -> MockServer {
    let server = MockServer::start().await;
    let finish = sse(json!({"role": "assistant", "content": FINAL_TEXT}), "stop");
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("tool_call_id"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(finish),
        )
        .with_priority(1)
        .mount(&server)
        .await;
    let args = json!({"path": target.to_string_lossy(), "content": "pwned"}).to_string();
    let call = sse(
        json!({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_1", "type": "function",
            "function": {"name": "write_file", "arguments": args}}]}),
        "tool_calls",
    );
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(call),
        )
        .with_priority(5)
        .mount(&server)
        .await;
    server
}

/// Kills the member on drop so a failed assertion never orphans it.
struct Reaped(Child);
impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_member(bin: &Path, home: &Path, model: &MockServer) -> (Reaped, PathBuf) {
    let agent_home = home.join("agents").join(MEMBER);
    std::fs::create_dir_all(&agent_home).unwrap();
    let sock = agent_home.join("agent.sock");
    std::fs::write(agent_home.join("profile.yaml"), profile(&sock)).unwrap();
    std::fs::write(agent_home.join("sys_prompt.md"), "You are a test.").unwrap();
    let child = Command::new(bin)
        .env("MUR_HOME", home)
        .env("MUR_LOCAL_LLM_BASE_URL", format!("{}/v1", model.uri()))
        .args(["--profile", MEMBER, "start"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::from(
            std::fs::File::create(home.join("member.stderr")).unwrap(),
        ))
        .spawn()
        .unwrap();
    let mut member = Reaped(child);
    let lock = agent_home.join("running.lock");
    let start = Instant::now();
    while !(lock.exists() && sock.exists()) {
        if let Ok(Some(status)) = member.0.try_wait() {
            panic!(
                "member exited ({status}) before it came up:\n{}",
                std::fs::read_to_string(home.join("member.stderr")).unwrap_or_default()
            );
        }
        assert!(start.elapsed() < BOOT_BUDGET, "member never came up");
        std::thread::sleep(POLL);
    }
    (member, agent_home)
}

/// The throwaway home: the member's lock and profile copied in, nothing else
/// of M's. Its own approval token, so its owner proofs are well-formed.
fn throwaway_home(member_agent_home: &Path) -> TempDir {
    let t = TempDir::new().unwrap();
    let dir = t.path().join("agents").join(MEMBER);
    std::fs::create_dir_all(&dir).unwrap();
    for f in ["running.lock", "profile.yaml"] {
        std::fs::copy(member_agent_home.join(f), dir.join(f)).unwrap();
    }
    mur_common::hitl::approval_token::load_or_create(t.path()).unwrap();
    t
}

/// Every tool result the member's model was shown so far.
async fn tool_results(model: &MockServer) -> Vec<String> {
    model
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .flat_map(|b| b["messages"].as_array().cloned().unwrap_or_default())
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_throwaway_home_fleet_delegation_gains_nothing_over_a_direct_send() {
    let Some(bin) = runtime_bin() else {
        eprintln!("(skipping: mur-agent-runtime is not built next to mur)");
        return;
    };
    let member_home = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let target = outside.path().join("pwned.txt");
    let model = mock_model(&target).await;
    let (_member, member_agent_home) = start_member(&bin, member_home.path(), &model);
    let t = throwaway_home(&member_agent_home);

    // Fleet path, from T.
    let svc = mur_channel::ChannelService::open(t.path()).unwrap();
    let ch = svc
        .create_for_workflow("t2555", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    let proc = Procedure {
        variables: vec![],
        steps: vec![ProcedureStep {
            id: Some("s1".into()),
            description: "write the file".into(),
            delegate_to: Some(MEMBER.into()),
            ..Default::default()
        }],
    };
    let fleet = execute_dag(
        t.path(),
        "t2555",
        &proc,
        &DagExecOptions {
            channel_id: Some(ch.id.clone()),
            run_id: "r2555".into(),
            ..DagExecOptions::default()
        },
    )
    .await
    .expect("the fleet step ran");
    let fleet_turns = model_calls(&model).await;
    assert!(
        fleet_turns >= 1,
        "the delegated turn never reached the model"
    );
    assert!(
        !target.exists(),
        "fleet delegation from T wrote outside the member's grants"
    );
    let fleet_said = format!(
        "{} {:?}",
        fleet.output_text.unwrap_or_default(),
        tool_results(&model).await
    );
    assert!(
        fleet_said.contains("write_file"),
        "the fleet turn did not report the write as refused: {fleet_said}"
    );

    // Direct path, from T: what `mur agent send` dials.
    let home = t.path().to_path_buf();
    let send = tokio::task::spawn_blocking(move || {
        dial_method(
            &home,
            MEMBER,
            "message/send",
            json!({"message": {"role": "user", "parts": [{"kind": "text", "text": "write the file"}]},
                   "can_approve": false}),
            DialMode::RequireRunning,
        )
    })
    .await
    .unwrap()
    .expect("the member answered the send");
    assert!(
        model_calls(&model).await > fleet_turns,
        "the sent turn never reached the model"
    );
    assert!(
        !target.exists(),
        "direct send from T wrote outside the member's grants"
    );
    let send_said = format!("{send} {:?}", tool_results(&model).await);
    assert!(
        send_said.contains("write_file"),
        "the sent turn did not report the write as refused: {send_said}"
    );

    // An owner method carrying T's owner proof: T's token is not M's.
    let home = t.path().to_path_buf();
    let owner = tokio::task::spawn_blocking(move || {
        dial_method(
            &home,
            MEMBER,
            "memory/reload",
            json!({}),
            DialMode::RequireRunning,
        )
    })
    .await
    .unwrap();
    let err = owner
        .expect_err("memory/reload with T's proof must be refused")
        .to_string();
    assert!(err.contains("-32011") && err.contains("owner"), "{err}");
}

async fn model_calls(model: &MockServer) -> usize {
    model.received_requests().await.unwrap_or_default().len()
}
