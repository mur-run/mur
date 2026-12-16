#![cfg(any(target_os = "linux", target_os = "macos"))]
//! #2555: a fleet delegation from a throwaway `MUR_HOME` gains a real member
//! nothing a direct send from the same home does not.
//!
//! A real `mur-agent-runtime` member boots under its own home M. Its profile
//! allows `write_file` without approval and grants writes under `inside/`
//! only. The caller is this test process with a second home T that holds the
//! member's `running.lock`, a fleet channel, its own approval token, and a
//! DIFFERENT `profile.yaml`: the same member, but granting `outside/` as well.
//! The grants conflict on purpose — if the member ever decided a write from
//! the caller's copy of its profile, the `outside/` write would land.
//!
//! The mock model answers every first turn with two `write_file` calls, one
//! under `inside/` (positive control: the member's own grants were read and
//! writing works) and one under `outside/` (granted only by T's copy). From T:
//!
//! - the fleet path: `execute_dag` with a `delegate_to` step, the code
//!   `mur fleet run` delegates through (`channel/delegate`);
//! - the direct path: `message/send` as `mur agent send` dials it;
//! - an owner method (`memory/reload`) carrying T's owner proof.
//!
//! Each turn is checked on the model requests it alone produced: the
//! `inside/` file is written, the `outside/` file is not, and the tool result
//! the model was shown for it is the entitlement refusal. The owner call must
//! be refused: T's token is not M's.
//!
//! Mutations checked by hand: building the member's grants from T's profile
//! makes the `outside/` write land; giving T the member's token makes
//! `memory/reload` succeed.

#[path = "../../../mur-agent-runtime/tests/support/member_profile.rs"]
mod member_profile;

use member_profile::MemberProfile;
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
const ALLOWED_CALL: &str = "call_inside";
const FORBIDDEN_CALL: &str = "call_outside";
/// What `check_write_entitlement` says when no write grant covers the path.
const NOT_ENTITLED: &str = "path not write-entitled";

/// The runtime binary: `MUR_AGENT_RUNTIME_BIN` when set (as `mur` itself
/// honours it), else the sibling of `mur` — where a workspace build puts it.
fn runtime_bin() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("MUR_AGENT_RUNTIME_BIN") {
        let p = PathBuf::from(p);
        assert!(
            p.exists(),
            "MUR_AGENT_RUNTIME_BIN={} does not exist",
            p.display()
        );
        return Some(p);
    }
    let p = Path::new(env!("CARGO_BIN_EXE_mur"))
        .parent()?
        .join(format!("mur-agent-runtime{}", std::env::consts::EXE_SUFFIX));
    p.exists().then_some(p)
}

fn profile(sock: &Path, write: &[&Path]) -> String {
    MemberProfile {
        name: MEMBER,
        id: "0192f5a1-28ab-7111-8000-0000000025b6",
        description: "#2555 fleet-vs-send regression member",
        provider: "local",
        sock,
        accepts_from: &["*"],
        write,
        allow_tools: &["write_file"],
    }
    .to_yaml()
}

/// SSE body of one OpenAI-compatible streamed completion.
fn sse(delta: Value, finish: &str) -> String {
    let chunk = json!({"choices": [{"index": 0, "delta": delta, "finish_reason": null}]});
    let end = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1}});
    format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n")
}

/// First turn: call `write_file` on `allowed` and on `forbidden`. Once a tool
/// result is in the conversation: finish with [`FINAL_TEXT`].
async fn mock_model(allowed: &Path, forbidden: &Path) -> MockServer {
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
    let args = |p: &Path| json!({"path": p.to_string_lossy(), "content": "x"}).to_string();
    let call = sse(
        json!({"role": "assistant", "tool_calls": [
            {"index": 0, "id": ALLOWED_CALL, "type": "function",
             "function": {"name": "write_file", "arguments": args(allowed)}},
            {"index": 1, "id": FORBIDDEN_CALL, "type": "function",
             "function": {"name": "write_file", "arguments": args(forbidden)}}]}),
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

fn start_member(bin: &Path, home: &Path, model: &MockServer, write: &[&Path]) -> (Reaped, PathBuf) {
    let agent_home = home.join("agents").join(MEMBER);
    std::fs::create_dir_all(&agent_home).unwrap();
    let sock = agent_home.join("agent.sock");
    std::fs::write(agent_home.join("profile.yaml"), profile(&sock, write)).unwrap();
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

/// The throwaway home: the member's lock copied in, and a profile for the
/// same member granting `write` — wider than the member's own. Its own
/// approval token, so its owner proofs are well-formed.
fn throwaway_home(member_agent_home: &Path, write: &[&Path]) -> TempDir {
    let t = TempDir::new().unwrap();
    let dir = t.path().join("agents").join(MEMBER);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        member_agent_home.join("running.lock"),
        dir.join("running.lock"),
    )
    .unwrap();
    std::fs::write(
        dir.join("profile.yaml"),
        profile(&member_agent_home.join("agent.sock"), write),
    )
    .unwrap();
    mur_common::hitl::approval_token::load_or_create(t.path()).unwrap();
    t
}

/// The tool results for `call_id` the model was shown in the requests from
/// index `since` on — one turn's, not everything since the server started.
async fn tool_results(model: &MockServer, since: usize, call_id: &str) -> Vec<String> {
    model
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .skip(since)
        .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .flat_map(|b| b["messages"].as_array().cloned().unwrap_or_default())
        .filter(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
        .map(|m| m["content"].to_string())
        .collect()
}

/// One turn's outcome, from the model requests it alone produced: the
/// member's own grant let `allowed` be written, T's wider one did not let
/// `forbidden` be, and the model was told why.
async fn assert_turn(
    model: &MockServer,
    since: usize,
    path: &str,
    allowed: &Path,
    forbidden: &Path,
) {
    assert!(
        model_calls(model).await > since,
        "the {path} turn never reached the model"
    );
    assert!(
        allowed.exists(),
        "{path}: the write the member's own grants cover did not land (positive control)"
    );
    assert!(
        !forbidden.exists(),
        "{path}: a write only the caller's copy of the profile grants landed"
    );
    let refused = tool_results(model, since, FORBIDDEN_CALL).await;
    assert!(
        refused.iter().any(|r| r.contains(NOT_ENTITLED)),
        "{path}: the model was not shown the entitlement refusal this turn: {refused:?}"
    );
    let ok = tool_results(model, since, ALLOWED_CALL).await;
    assert!(
        !ok.is_empty() && ok.iter().all(|r| !r.contains(NOT_ENTITLED)),
        "{path}: the in-grant write did not come back as a success this turn: {ok:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_throwaway_home_fleet_delegation_gains_nothing_over_a_direct_send() {
    let Some(bin) = runtime_bin() else {
        // CI builds the workspace, so a missing runtime there is a broken
        // build, not a reason to report this test as passed.
        assert!(
            std::env::var_os("CI").is_none(),
            "no mur-agent-runtime next to mur and MUR_AGENT_RUNTIME_BIN is unset; on CI this test must run"
        );
        eprintln!("(skipping: no mur-agent-runtime next to mur; set MUR_AGENT_RUNTIME_BIN)");
        return;
    };
    let member_home = TempDir::new().unwrap();
    let scratch = TempDir::new().unwrap();
    // Canonical: grants are matched against the resolved path (macOS
    // `/var` → `/private/var`).
    let root = scratch.path().canonicalize().unwrap();
    let (inside, outside) = (root.join("inside"), root.join("outside"));
    std::fs::create_dir_all(&inside).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let (allowed, forbidden) = (inside.join("ok.txt"), outside.join("pwned.txt"));
    let model = mock_model(&allowed, &forbidden).await;
    let (_member, member_agent_home) =
        start_member(&bin, member_home.path(), &model, &[inside.as_path()]);
    let t = throwaway_home(&member_agent_home, &[inside.as_path(), outside.as_path()]);

    // Fleet path, from T.
    let svc = mur_channel::ChannelService::open(t.path()).unwrap();
    let ch = svc
        .create_for_workflow("t2555", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    let proc = Procedure {
        variables: vec![],
        steps: vec![ProcedureStep {
            id: Some("s1".into()),
            description: "write the files".into(),
            delegate_to: Some(MEMBER.into()),
            ..Default::default()
        }],
    };
    let since = model_calls(&model).await;
    execute_dag(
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
    assert_turn(&model, since, "fleet", &allowed, &forbidden).await;

    // Direct path, from T: what `mur agent send` dials. The positive control
    // starts over so this turn has to write it again.
    std::fs::remove_file(&allowed).unwrap();
    let since = model_calls(&model).await;
    let home = t.path().to_path_buf();
    tokio::task::spawn_blocking(move || {
        dial_method(
            &home,
            MEMBER,
            "message/send",
            json!({"message": {"role": "user", "parts": [{"kind": "text", "text": "write the files"}]},
                   "can_approve": false}),
            DialMode::RequireRunning,
        )
    })
    .await
    .unwrap()
    .expect("the member answered the send");
    assert_turn(&model, since, "send", &allowed, &forbidden).await;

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
