//! Red test for the HITL self-approval gap (open items 013579d5e612 /
//! 82b410879b5e).
//!
//! The agent's own socket (`<mur_home>/agents/<name>/agent.sock`) is inside
//! the sandbox's unix-socket allow list, and `serve_unix` discards the peer
//! credentials it reads. So any same-uid process — including a tool the agent
//! spawned — can connect, read `tool/approval_needed`, and answer
//! `tool/hitl_respond` with `allow: true` for the very call it is waiting on.
//!
//! This drives the real pieces end to end: `serve_unix` + the real
//! `HitlRespondHandler` + the real `BatchGate`, wired to the same fallback
//! notifier the supervisor uses (`sock_notif_tx`). The only thing the
//! "attacker" does is what any socket client can do.
//!
//! Expected (secure) behavior: an approval from an unauthenticated socket
//! caller must NOT release the gate, and must not use it up either — the
//! human's answer, carrying the home's approval token, still lands. A deny
//! needs no token.

use super::HitlRespondHandler;
use crate::hitl::HitlApprovals;
use crate::hitl::authority::ApprovalAuthority;
use crate::hitl::batch::{BatchGate, PendingCall};
use crate::protocol::a2a_server::Dispatcher;
use crate::transport::unix_socket::serve_unix;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// Long enough that a timeout can never be mistaken for a decision.
const GATE_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound on how long the attacker waits for the prompt.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

const TOKEN: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

struct Rig {
    lines: tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    write: tokio::net::unix::OwnedWriteHalf,
    gate: tokio::task::JoinHandle<std::collections::HashMap<String, crate::hitl::HitlDecision>>,
    hitl_id: String,
    /// The gate's decision store, when the rig was built with one.
    store: Option<Arc<crate::hitl::store::ChannelDecisionStore>>,
    _tmp: tempfile::TempDir,
}

/// The real socket + handler + gate, with one dangerous call pending and its
/// prompt already read off the socket by the caller.
async fn rig() -> Rig {
    rig_with(Default::default()).await
}

/// `rig`, sharing `trust` between `shim/hello`, `tool/hitl_respond` and the
/// gate — the wiring `build_dispatcher` does through the runner.
async fn rig_with(trust: crate::hitl::shim_ticket::ShimTrust) -> Rig {
    rig_full(trust, false).await
}

/// `rig`, with the gate remembering decisions in a real signed
/// `ChannelDecisionStore` under the rig's temp home.
async fn rig_remembering() -> Rig {
    rig_full(Default::default(), true).await
}

async fn rig_full(trust: crate::hitl::shim_ticket::ShimTrust, remember: bool) -> Rig {
    let tmp = tempfile::TempDir::new().unwrap();
    let store = remember.then(|| {
        Arc::new(crate::hitl::store::ChannelDecisionStore::new(
            tmp.path().to_path_buf(),
            "qa".into(),
            Arc::new(mur_common::identity::AgentIdentity::generate()),
            0,
        ))
    });
    let gate_store: Option<Arc<dyn crate::hitl::store::DecisionStore>> = store
        .clone()
        .map(|s| s as Arc<dyn crate::hitl::store::DecisionStore>);
    let sock = tmp.path().join("agent.sock");

    let approvals: HitlApprovals = Default::default();
    let (notif_tx, notif_rx) = tokio::sync::mpsc::channel::<Value>(16);

    let mut d = Dispatcher::new();
    d.register(
        "tool/hitl_respond",
        Box::new(HitlRespondHandler {
            reviewer: None,
            pending_approvals: approvals.clone(),
            authority: ApprovalAuthority::new(Some(TOKEN.into()), true),
            shim_trust: trust.clone(),
            parking: Default::default(),
        }),
    );
    d.register(
        "shim/hello",
        Box::new(crate::protocol::methods::shim::ShimHelloHandler {
            trust: trust.clone(),
        }),
    );
    let d = Arc::new(d);
    let bind = sock.clone();
    tokio::spawn(async move {
        let _ = serve_unix(d, bind, notif_rx).await;
    });
    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Any process that can connect to the socket.
    let stream = UnixStream::connect(&sock).await.expect("connect");
    let (read, write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();

    // The gate asks for approval of a dangerous call, exactly as
    // GuardedToolCall does when no per-task sink is routed.
    let gate_approvals = approvals.clone();
    let gate_notifier = notif_tx.clone();
    let gate_trust = trust.clone();
    let gate = tokio::spawn(async move {
        let gate = BatchGate {
            task_id: "t-self-approve",
            timeout: GATE_TIMEOUT,
            approvals: &gate_approvals,
            notifier: &gate_notifier,
            store: gate_store.as_ref(),
            remember: true,
            shim_trust: Some(&gate_trust),
            parking: None,
            background_watch: None,
            reviewer_registry: None,
        };
        gate.resolve(vec![PendingCall {
            call_id: "c1".into(),
            step_id: "s1".into(),
            tool_name: "bash".into(),
            tool_input: json!({"command": "rm -rf ~/important"}),
            action_hash: "h1".into(),
            risk: None,
            one_shot: false,
            origin: Default::default(),
            static_risk: mur_common::hitl::RiskTier::Destructive,
            reviewer: Default::default(),
        }])
        .await
    });

    let hitl_id = tokio::time::timeout(READ_TIMEOUT, async {
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
            if v["method"] == "tool/approval_needed" {
                return v["params"]["calls"][0]["hitl_id"]
                    .as_str()
                    .map(String::from);
            }
        }
        None
    })
    .await
    .expect("approval prompt never reached the socket")
    .expect("prompt carried no hitl_id");

    Rig {
        lines,
        write,
        gate,
        hitl_id,
        store,
        _tmp: tmp,
    }
}

impl Rig {
    /// Send one `tool/hitl_respond` and return its JSON-RPC response.
    async fn respond(&mut self, id: u64, params: Value) -> Value {
        self.call(id, "tool/hitl_respond", params).await
    }

    async fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
        let req = json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params,
        });
        self.write
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
        tokio::time::timeout(READ_TIMEOUT, async {
            while let Some(line) = self.lines.next_line().await.unwrap() {
                let v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                if v["id"] == json!(id) {
                    return v;
                }
            }
            Value::Null
        })
        .await
        .expect("no response from the agent")
    }
}

#[tokio::test]
async fn socket_caller_cannot_approve_its_own_pending_call() {
    let mut r = rig().await;
    let id = r.hitl_id.clone();

    // No token, then a wrong one: both refused with their own code.
    for (n, params) in [
        (1, json!({ "hitl_id": id, "allow": true, "surface": "hub" })),
        (
            2,
            json!({ "hitl_id": id, "allow": true, "surface": "hub", "approval_token": "0".repeat(64) }),
        ),
    ] {
        let resp = r.respond(n, params).await;
        assert_eq!(resp["error"]["code"], -32013, "{resp}");
        let msg = resp["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("approval refused"), "{msg}");
        assert!(!msg.contains(TOKEN), "the refusal must not echo the token");
    }
    assert!(
        !r.gate.is_finished(),
        "SELF-APPROVAL: an unauthenticated socket caller settled the HITL gate"
    );

    // The refusal did not use up the gate: the human's answer still lands.
    let resp = r
        .respond(
            3,
            json!({ "hitl_id": id, "allow": true, "surface": "hub", "approval_token": TOKEN }),
        )
        .await;
    assert!(resp["error"].is_null(), "{resp}");
    let decisions = r.gate.await.unwrap();
    let d = decisions.get("c1").expect("gate returned no decision");
    assert!(d.allow, "a token-bearing allow must release the gate");
    assert_eq!(d.surface.as_deref(), Some("hub"));
}

#[tokio::test]
async fn anyone_may_deny_without_a_token() {
    let mut r = rig().await;
    let id = r.hitl_id.clone();
    let resp = r
        .respond(
            1,
            json!({ "hitl_id": id, "allow": false, "surface": "hub" }),
        )
        .await;
    assert!(resp["error"].is_null(), "{resp}");
    let decisions = r.gate.await.unwrap();
    assert!(!decisions.get("c1").expect("no decision").allow);
}

/// #2637. An unauthenticated deny still blocks the call, but its asserted
/// surface is only a claim: it must reach the gate as `unknown`, so a
/// remembered deny can never replay as the owner's decision.
#[tokio::test]
async fn an_unauthenticated_deny_blocks_but_is_not_recorded_as_human() {
    let mut r = rig().await;
    let id = r.hitl_id.clone();
    let resp = r
        .respond(
            1,
            json!({ "hitl_id": id, "allow": false, "surface": "cli" }),
        )
        .await;
    assert!(resp["error"].is_null(), "{resp}");
    let decisions = r.gate.await.unwrap();
    let d = decisions.get("c1").expect("no decision");
    assert!(!d.allow, "the deny must still block");
    assert_eq!(
        d.surface.as_deref(),
        Some(mur_common::hitl::surface::UNKNOWN_SURFACE)
    );
}

/// The positive control: a deny that proves it is the owner keeps its surface.
#[tokio::test]
async fn an_authenticated_deny_keeps_its_human_surface() {
    let mut r = rig().await;
    let id = r.hitl_id.clone();
    let resp = r
        .respond(
            1,
            json!({ "hitl_id": id, "allow": false, "surface": "cli", "approval_token": TOKEN }),
        )
        .await;
    assert!(resp["error"].is_null(), "{resp}");
    let decisions = r.gate.await.unwrap();
    let d = decisions.get("c1").expect("no decision");
    assert!(!d.allow);
    assert_eq!(d.surface.as_deref(), Some("cli"));
}

/// #2637 end to end: the gate records what the handler hands it, and the
/// remembered-decision read-back (`live_decisions`) is what would replay.
/// Returns the live entry for the pending call's hash, if any.
async fn remembered_deny(token: Option<&str>) -> Option<crate::hitl::remembered::LiveDecision> {
    let mut r = rig_remembering().await;
    let mut p = json!({ "hitl_id": r.hitl_id.clone(), "allow": false, "surface": "cli" });
    if let Some(t) = token {
        p[mur_common::hitl::approval_token::PARAM] = json!(t);
    }
    let resp = r.respond(1, p).await;
    assert!(resp["error"].is_null(), "{resp}");
    let d = r.gate.await.unwrap();
    assert!(!d["c1"].allow, "the deny must block either way");
    let store = r.store.expect("rig_remembering has a store");
    // The row is written regardless; only its surface differs.
    let logged = mur_channel::ChannelService::open(r._tmp.path())
        .and_then(|svc| {
            let marker = r
                ._tmp
                .path()
                .join("agents/qa")
                .join(mur_common::agent::HITL_CHANNEL_FILE);
            let id = std::fs::read_to_string(marker)?.trim().to_string();
            svc.load_events(&id)
        })
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == mur_common::channel::EventKind::HitlResponse)
        .count();
    assert_eq!(logged, 1, "the deny must be in the log");
    store
        .list()
        .unwrap()
        .into_iter()
        .find(|l| l.action_hash == "h1")
}

#[tokio::test]
async fn a_forged_deny_is_logged_as_unknown_and_never_replays() {
    assert!(
        remembered_deny(None).await.is_none(),
        "an unauthenticated deny must not be a live remembered decision"
    );
}

#[tokio::test]
async fn an_owners_deny_is_remembered_under_its_surface() {
    let live = remembered_deny(Some(TOKEN))
        .await
        .expect("an authenticated deny is remembered");
    assert!(!live.allow);
    assert_eq!(live.surface, "cli");
}

const TASK: &str = "t-self-approve";

/// The test process is the socket peer. Binding its PARENT as "the CLI"
/// makes this connection a real descendant — `LOCAL_PEERPID` /
/// `SO_PEERCRED` and the process-tree walk are the production ones.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn parent_pid() -> u32 {
    std::os::unix::process::parent_id()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn the_turns_own_shim_may_not_allow_without_the_home_token() {
    // #2747: the shim only relays an MCP client's answer, so even the turn's
    // own redeemed shim may deny but never allow.
    let trust = crate::hitl::shim_ticket::ShimTrust::default();
    let t = trust.issue(TASK);
    t.bind_cli_pid(parent_pid());
    let mut r = rig_with(trust).await;
    let id = r.hitl_id.clone();

    let hello = r
        .call(
            1,
            "shim/hello",
            json!({ "task_id": TASK, "ticket": t.ticket }),
        )
        .await;
    assert!(hello["error"].is_null(), "{hello}");
    let resp = r
        .respond(2, json!({ "hitl_id": id, "allow": true, "surface": "cli" }))
        .await;
    assert_eq!(resp["error"]["code"], -32013, "{resp}");
    assert!(!r.gate.is_finished(), "a relayed allow settled the gate");

    // Its deny still blocks, recorded under the non-human `mcp` surface
    // whatever surface it claimed.
    let resp = r
        .respond(
            3,
            json!({ "hitl_id": id, "allow": false, "surface": "cli" }),
        )
        .await;
    assert!(resp["error"].is_null(), "{resp}");
    let d = &r.gate.await.unwrap()["c1"];
    assert!(!d.allow);
    assert_eq!(
        d.surface.as_deref(),
        Some(mur_common::hitl::surface::MCP_SURFACE)
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn a_leaked_ticket_from_outside_the_cli_lineage_approves_nothing() {
    // Bound to our own pid: we are not a STRICT descendant of ourselves,
    // exactly the position of an agent `bash` job (child of the runtime,
    // sibling of the CLI) that read the MCP config.
    let trust = crate::hitl::shim_ticket::ShimTrust::default();
    let t = trust.issue(TASK);
    t.bind_cli_pid(std::process::id());
    let mut r = rig_with(trust).await;
    let id = r.hitl_id.clone();

    let hello = r
        .call(
            1,
            "shim/hello",
            json!({ "task_id": TASK, "ticket": t.ticket }),
        )
        .await;
    assert_eq!(hello["error"]["code"], -32013, "{hello}");
    let resp = r
        .respond(2, json!({ "hitl_id": id, "allow": true, "surface": "cli" }))
        .await;
    assert_eq!(resp["error"]["code"], -32013, "{resp}");
    assert!(!r.gate.is_finished(), "a leaked ticket settled the gate");

    // Still answerable by the human.
    let resp = r
        .respond(
            3,
            json!({ "hitl_id": id, "allow": true, "surface": "hub", "approval_token": TOKEN }),
        )
        .await;
    assert!(resp["error"].is_null(), "{resp}");
    assert!(r.gate.await.unwrap()["c1"].allow);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn a_trusted_shim_cannot_allow_another_tasks_approval() {
    let trust = crate::hitl::shim_ticket::ShimTrust::default();
    let other = trust.issue("some-other-task");
    other.bind_cli_pid(parent_pid());
    let mine = trust.issue(TASK);
    mine.bind_cli_pid(parent_pid());
    let mut r = rig_with(trust).await;
    let id = r.hitl_id.clone();

    let hello = r
        .call(
            1,
            "shim/hello",
            json!({ "task_id": "some-other-task", "ticket": other.ticket }),
        )
        .await;
    assert!(hello["error"].is_null(), "{hello}");
    let resp = r
        .respond(2, json!({ "hitl_id": id, "allow": true, "surface": "cli" }))
        .await;
    assert_eq!(resp["error"]["code"], -32013, "{resp}");
    assert!(
        !r.gate.is_finished(),
        "cross-task shim approval settled the gate"
    );
}
