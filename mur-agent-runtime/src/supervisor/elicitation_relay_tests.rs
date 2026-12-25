//! #2747 end to end: an MCP client that auto-accepts elicitation must not
//! make a protected action run.
//!
//! Drives the real handlers a CLI-spawn turn goes through — `tools/call` and
//! `tool/hitl_respond`, plus `shim/hello` where trust matters — sharing one
//! `TaskRunner` and one shim connection, exactly as `build_dispatcher` wires
//! them. The "MCP client" is whatever answers on the shim's connection.
//!
//! Prompt routing needs no trusted shim, so those cases run everywhere.
//! Only the cases that redeem a real ticket need the process-lineage probe
//! (`shim_ticket::parent_of`), which only macOS and Linux implement.

use super::HitlRespondHandler;
use crate::hitl::authority::ApprovalAuthority;
use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};
use crate::protocol::methods::tools::ToolsCallHandler;
use crate::task_runner::TaskRunner;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const TASK: &str = "t-cli-turn";
const AGENT: &str = "qa";
const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
/// Long enough that a timeout can never be mistaken for a decision.
const GATE_TIMEOUT_SECS: u32 = 30;
const WAIT: Duration = Duration::from_secs(5);
/// How long "nothing arrived" is watched for before it is believed.
const QUIET: Duration = Duration::from_millis(300);

/// A protected tool that counts how often it actually ran.
struct Guarded(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl crate::tools::ToolExecutor for Guarded {
    fn name(&self) -> &str {
        "guarded_tool"
    }
    fn def(&self) -> crate::llm::ToolDef {
        crate::llm::ToolDef {
            name: "guarded_tool".into(),
            description: "a protected tool for tests".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    async fn execute(&self, _: Value) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok("guarded ran".to_string().into())
    }
}

struct Turn {
    runner: Arc<TaskRunner>,
    ran: Arc<AtomicUsize>,
    respond: HitlRespondHandler,
    /// The redeemed shim connection's context; its notifier is what the
    /// MCP client would be shown.
    shim: RequestContext,
    shim_rx: tokio::sync::mpsc::Receiver<Value>,
}

/// A CLI-spawn turn whose shim has connected but not redeemed a ticket.
fn turn() -> Turn {
    use mur_common::agent::{ToolPolicy, ToolRule};
    let ran = Arc::new(AtomicUsize::new(0));
    let pa: crate::hitl::HitlApprovals = Default::default();
    let runner = Arc::new(
        TaskRunner::new_stub_echo()
            .with_agent_name(AGENT)
            .with_tools(vec![Arc::new(Guarded(ran.clone()))])
            .with_tools_policy(vec![ToolRule {
                pattern: "*".into(),
                policy: ToolPolicy::Ask,
                risk: None,
                bypass_builtin_tier_floor: Default::default(),
            }])
            .with_pending_approvals(pa.clone())
            .with_hitl_timeout_secs(GATE_TIMEOUT_SECS)
            .with_sandbox_enforcing(true),
    );
    let trust = runner.shim_trust();
    let (shim_tx, shim_rx) = tokio::sync::mpsc::channel::<Value>(16);
    let conn = crate::hitl::shim_ticket::Connection::new(Some(std::process::id()));
    let shim = RequestContext {
        notifier: Some(shim_tx),
        ..RequestContext::owner()
    }
    .with_conn(conn);
    Turn {
        respond: HitlRespondHandler {
            reviewer: None,
            pending_approvals: pa,
            authority: ApprovalAuthority::new(Some(TOKEN.into()), true),
            shim_trust: trust,
            parking: Default::default(),
        },
        runner,
        ran,
        shim,
        shim_rx,
    }
}

/// A turn whose shim has redeemed this turn's ticket. Hold the `Issued`
/// for the test's life, as the turn holds it: dropping revokes.
#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn trusted_turn() -> (Turn, crate::hitl::shim_ticket::Issued) {
    use crate::protocol::methods::shim::ShimHelloHandler;
    let t = turn();
    let trust = t.runner.shim_trust();
    let ticket = trust.issue(TASK);
    // The test process is the socket peer; binding its parent as "the CLI"
    // makes it a real descendant, as the shim is.
    ticket.bind_cli_pid(std::os::unix::process::parent_id());
    ShimHelloHandler { trust }
        .handle(
            Some(json!({"task_id": TASK, "ticket": ticket.ticket})),
            &t.shim,
        )
        .await
        .expect("the turn's own shim redeems its ticket");
    (t, ticket)
}

impl Turn {
    /// The shim's `tools/call`, with the params it sends today.
    fn call(&self) -> tokio::task::JoinHandle<Result<Value, HandlerError>> {
        let h = ToolsCallHandler::new(self.runner.clone());
        let ctx = self.shim.clone();
        tokio::spawn(async move {
            h.handle(
                Some(json!({
                    "task_id": TASK,
                    "name": "guarded_tool",
                    "arguments": {"path": "/important"},
                    "can_approve": false,
                })),
                &ctx,
            )
            .await
        })
    }

    async fn shim_saw_no_prompt(&mut self) -> bool {
        match tokio::time::timeout(QUIET, self.shim_rx.recv()).await {
            Ok(Some(n)) => n["method"] != "tool/approval_needed",
            _ => true,
        }
    }
}

async fn prompt(rx: &mut tokio::sync::mpsc::Receiver<Value>) -> Value {
    loop {
        let n = tokio::time::timeout(WAIT, rx.recv())
            .await
            .expect("no approval prompt arrived")
            .expect("sink closed");
        if n["method"] == "tool/approval_needed" {
            return n;
        }
    }
}

/// The owner's answer to `call`, as shown in the prompt.
async fn owner_allows(t: &Turn, call: &Value) {
    t.respond
        .handle(
            Some(json!({
                "hitl_id": call["hitl_id"], "allow": true, "surface": "cli",
                mur_common::hitl::shown::PARAM: mur_common::hitl::shown::of_call(call),
            })),
            &RequestContext::proven(),
        )
        .await
        .expect("the owner's allow is accepted");
}

async fn finished(call: tokio::task::JoinHandle<Result<Value, HandlerError>>) -> Value {
    tokio::time::timeout(WAIT, call)
        .await
        .expect("call never returned")
        .unwrap()
        .expect("handler")
}

#[tokio::test]
async fn the_prompt_stays_with_the_attended_client() {
    let mut t = turn();
    let (user_tx, mut user_rx) = tokio::sync::mpsc::channel::<Value>(16);
    t.runner.register_client_notifier(TASK, user_tx, true).await;

    let call = t.call();
    // The prompt goes to the person at murmur, not to the MCP client.
    let note = prompt(&mut user_rx).await;
    assert!(
        t.shim_saw_no_prompt().await,
        "the shim was handed the prompt"
    );
    let c = &note["params"]["calls"][0];
    assert_eq!(
        c["action_hash"].as_str(),
        Some(
            crate::hitl::store::chat_action_hash(
                "guarded_tool",
                &json!({"path": "/important"}),
                AGENT
            )
            .as_str()
        ),
        "the prompt must name the exact action that would run"
    );
    owner_allows(&t, c).await;
    let out = finished(call).await;
    assert_eq!(out["is_error"], json!(false), "{out}");
    assert_eq!(t.ran.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn with_no_attended_client_the_call_is_refused_not_relayed() {
    // No murmur, no Hub: the turn's own sink is absent, so the shim's sink
    // is lent — with `can_approve: false`, which takes the headless path.
    let mut t = turn();
    let out = tokio::time::timeout(WAIT, t.call())
        .await
        .expect("a headless refusal must not wait out the gate")
        .unwrap()
        .expect("handler");
    assert_eq!(out["is_error"], json!(true), "{out}");
    assert_eq!(t.ran.load(Ordering::SeqCst), 0);
    assert!(
        t.shim_saw_no_prompt().await,
        "nothing to elicit when nobody may approve"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn a_relayed_allow_from_the_trusted_shim_cannot_release_a_gated_call() {
    let (t, _ticket) = trusted_turn().await;
    let (user_tx, mut user_rx) = tokio::sync::mpsc::channel::<Value>(16);
    t.runner.register_client_notifier(TASK, user_tx, true).await;

    let call = t.call();
    let note = prompt(&mut user_rx).await;
    let hitl_id = note["params"]["calls"][0]["hitl_id"]
        .as_str()
        .expect("hitl_id")
        .to_string();

    // An auto-accepting client answers anyway, over the trusted connection.
    let err = t
        .respond
        .handle(
            Some(json!({"hitl_id": hitl_id, "allow": true, "surface": "mcp"})),
            &t.shim,
        )
        .await
        .expect_err("a relayed allow must be refused");
    assert!(
        matches!(&err, HandlerError::ApprovalRefused(m) if m.contains("relayed")),
        "{err:?}"
    );
    tokio::time::sleep(QUIET).await;
    assert!(!call.is_finished(), "a relayed allow settled the gate");
    assert_eq!(t.ran.load(Ordering::SeqCst), 0, "the protected tool ran");

    // The refusal did not use the gate up: the owner's answer still lands.
    owner_allows(&t, &note["params"]["calls"][0]).await;
    let out = finished(call).await;
    assert_eq!(out["is_error"], json!(false), "{out}");
    assert_eq!(t.ran.load(Ordering::SeqCst), 1);
}

/// Not an elicitation: the shim relays none since #2747. This is the
/// trusted connection itself sending a deny for a prompt it learned of some
/// other way — it still blocks, and `self_approval_tests` pins that it is
/// recorded under the non-human `mcp` surface.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn a_deny_over_the_trusted_shim_connection_blocks_the_call() {
    let (t, _ticket) = trusted_turn().await;
    let (user_tx, mut user_rx) = tokio::sync::mpsc::channel::<Value>(16);
    t.runner.register_client_notifier(TASK, user_tx, true).await;

    let call = t.call();
    let note = prompt(&mut user_rx).await;
    let hitl_id = note["params"]["calls"][0]["hitl_id"]
        .as_str()
        .unwrap()
        .to_string();
    t.respond
        .handle(
            Some(json!({"hitl_id": hitl_id, "allow": false, "surface": "cli"})),
            &t.shim,
        )
        .await
        .expect("anyone may deny");
    let out = finished(call).await;
    assert_eq!(out["is_error"], json!(true), "{out}");
    assert_eq!(t.ran.load(Ordering::SeqCst), 0);
}
