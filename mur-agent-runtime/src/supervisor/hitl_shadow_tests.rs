//! Reviewer spec §9 merge gate, runtime half: `hitl/shadow_verdict` writes an
//! audit note and nothing else. It never answers the pending approval, never
//! becomes a remembered decision, and only a caller with the owner's proof can
//! write one, about a call the runtime itself marked.

use std::path::PathBuf;
use std::sync::Arc;

use mur_common::channel::EventKind;
use mur_common::hitl::reviewer::verdict::SHADOW_PAYLOAD_KEY;
use mur_common::identity::AgentIdentity;
use serde_json::{Value, json};

use super::HitlRespondHandler;
use crate::hitl::HitlApprovals;
use crate::hitl::authority::ApprovalAuthority;
use crate::hitl::batch::{EligibleCall, ReviewerTriage};
use crate::hitl::reviewer_registry::ReviewerRegistry;
use crate::hitl::store::{ChannelDecisionStore, DecisionStore, SHADOW_KEY_PREFIX};
use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};
use crate::protocol::methods::hitl_shadow::HitlShadowHandler;

pub(super) const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const AGENT: &str = "qa";
pub(super) const HASH: &str = "hash-h1";

pub(super) struct Rig {
    pub(super) tmp: tempfile::TempDir,
    pub(super) identity: Arc<AgentIdentity>,
    pub(super) store: Arc<ChannelDecisionStore>,
    pub(super) registry: Arc<ReviewerRegistry>,
    pub(super) handler: HitlShadowHandler,
}

pub(super) fn rig() -> Rig {
    let tmp = tempfile::tempdir().unwrap();
    let identity = Arc::new(AgentIdentity::generate());
    let store = Arc::new(ChannelDecisionStore::new(
        tmp.path().to_path_buf(),
        AGENT.into(),
        identity.clone(),
        0,
    ));
    let registry = Arc::new(ReviewerRegistry::default());
    registry.insert(
        "h1",
        HASH,
        &ReviewerTriage::Eligible(EligibleCall {
            paths: vec![PathBuf::from("/track/build/out")],
            bytes: Some(42),
            track_root: PathBuf::from("/track"),
            cwd: "/t".into(),
        }),
    );
    let handler = HitlShadowHandler::new(
        store.clone(),
        registry.clone(),
        ApprovalAuthority::new(Some(TOKEN.into()), true),
    );
    Rig {
        tmp,
        identity,
        store,
        registry,
        handler,
    }
}

pub(super) fn params(hitl_id: &str) -> Value {
    json!({
        "hitl_id": hitl_id,
        "model_id": "local/test",
        "decision": "allow",
        "matches_user_request": true,
        "blast_radius": "turn_track",
        "reason": "user asked to clean build output",
        "latency_ms": 120,
    })
}

/// Send a verdict with the owner's proof.
pub(super) async fn call(r: &Rig, p: Value) -> Result<Value, HandlerError> {
    r.handler.handle(Some(p), &RequestContext::proven()).await
}

/// Every event in the store's channel, or none if it was never created.
pub(super) fn events(r: &Rig) -> (String, Vec<mur_common::channel::ChannelEvent>) {
    let marker = r
        .tmp
        .path()
        .join("agents")
        .join(AGENT)
        .join(mur_common::agent::HITL_CHANNEL_FILE);
    let Ok(id) = std::fs::read_to_string(marker) else {
        return (String::new(), Vec::new());
    };
    let id = id.trim().to_string();
    let svc = mur_channel::ChannelService::open(r.tmp.path()).unwrap();
    let ev = svc.load_events(&id).unwrap();
    (id, ev)
}

#[tokio::test]
async fn hitl_shadow_allow_never_answers_the_pending_approval() {
    let r = rig();
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    let waiting_on = json!({ "tool_name": "bash", "tool_input": { "command": "rm -rf out" } });
    approvals.lock().await.insert(
        "h1".into(),
        crate::hitl::WaitingApproval::new(tx, &waiting_on),
    );

    let v = call(&r, params("h1")).await.unwrap();
    assert_eq!(v, json!({ "recorded": true }));

    assert!(approvals.lock().await.contains_key("h1"), "still parked");
    assert!(
        matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ),
        "the shadow allow must not reach the gate"
    );
    assert_eq!(r.store.lookup(HASH).await, None, "nothing remembered");

    // The human still decides, through the unchanged handler.
    let respond = HitlRespondHandler {
        reviewer: None,
        pending_approvals: approvals.clone(),
        authority: ApprovalAuthority::new(Some(TOKEN.into()), true),
        shim_trust: Default::default(),
        parking: Default::default(),
    };
    respond
        .handle(
            Some(json!({
                "hitl_id": "h1", "allow": false, "surface": "cli",
                mur_common::hitl::shown::PARAM: mur_common::hitl::shown::of_call(&waiting_on),
            })),
            &RequestContext::proven(),
        )
        .await
        .unwrap();
    let d = rx.try_recv().expect("the human's answer lands");
    assert!(!d.allow);
    assert_eq!(d.surface.as_deref(), Some("cli"));
}

#[tokio::test]
async fn hitl_shadow_unknown_id_is_refused_and_writes_nothing() {
    let r = rig();
    let e = call(&r, params("never-marked")).await.unwrap_err();
    assert!(matches!(e, HandlerError::InvalidParams(_)), "{e:?}");
    assert!(events(&r).1.is_empty());
}

#[tokio::test]
async fn hitl_shadow_needs_the_owners_proof() {
    use crate::hitl::authority::AnswerProof;
    use mur_common::owner_call::Refusal;
    let r = rig();
    for answer_proof in [
        AnswerProof::Missing,
        AnswerProof::Refused(Refusal::Mismatch),
    ] {
        let ctx = RequestContext {
            answer_proof,
            ..Default::default()
        };
        let e = r
            .handler
            .handle(Some(params("h1")), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(e, HandlerError::ApprovalRefused(_)), "{e:?}");
    }
    assert!(events(&r).1.is_empty());
    assert!(
        !r.registry.spent("h1"),
        "a refused write leaves the call open"
    );
}

#[tokio::test]
async fn hitl_shadow_malformed_params_do_not_spend_the_call() {
    let r = rig();
    let mut p = params("h1");
    p["decision"] = json!("run");
    let e = call(&r, p).await.unwrap_err();
    assert!(matches!(e, HandlerError::InvalidParams(_)), "{e:?}");
    assert!(call(&r, params("h1")).await.is_ok());
}

#[tokio::test]
async fn hitl_shadow_writes_a_signed_note_that_decides_nothing() {
    let r = rig();
    let mut p = params("h1");
    p["action_hash"] = json!("forged-by-caller");
    p["reason"] = json!("y".repeat(400));
    call(&r, p).await.unwrap();

    let (id, ev) = events(&r);
    assert_eq!(ev.len(), 1, "{ev:?}");
    let e = &ev[0];
    assert_eq!(e.kind, EventKind::Note);
    assert_eq!(
        e.idempotency_key.as_deref(),
        Some(format!("{SHADOW_KEY_PREFIX}h1").as_str())
    );
    let pubkey = r.identity.verifying_key_bytes();
    assert!(
        mur_channel::sign::verify_one(&id, e, &pubkey, true),
        "signed"
    );
    let note = &e.payload[SHADOW_PAYLOAD_KEY];
    assert_eq!(note["action_hash"], HASH, "from the registry, not params");
    assert_eq!(note["eligible_bytes"], 42);
    assert_eq!(note["decision"], "allow");
    let reason = note["reason"].as_str().unwrap();
    assert!(reason.chars().count() <= mur_common::hitl::reviewer::verdict::MAX_REASON_CHARS);
    assert!(
        crate::hitl::remembered::live_decisions(&id, &ev, &pubkey, chrono::Utc::now()).is_empty(),
        "a shadow note is never a live decision"
    );
}

#[tokio::test]
async fn hitl_shadow_second_verdict_for_a_call_is_not_recorded() {
    let r = rig();
    assert_eq!(
        call(&r, params("h1")).await.unwrap(),
        json!({ "recorded": true })
    );
    assert_eq!(
        call(&r, params("h1")).await.unwrap(),
        json!({ "recorded": false })
    );
    assert_eq!(events(&r).1.len(), 1);
}

#[tokio::test]
async fn hitl_shadow_reason_is_redacted() {
    let r = rig();
    let mut p = params("h1");
    p["reason"] = json!("key sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789 found");
    call(&r, p).await.unwrap();
    let (_, ev) = events(&r);
    let reason = ev[0].payload[SHADOW_PAYLOAD_KEY]["reason"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!reason.contains("abcdefghijklmnop"), "{reason}");
}
