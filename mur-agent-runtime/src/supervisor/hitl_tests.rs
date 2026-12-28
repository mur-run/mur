use super::*;
use crate::hitl::HitlDecision;
use crate::protocol::a2a_server::MethodHandler;
use serde_json::json;
use std::time::Duration;
use tokio::sync::oneshot;

const TEST_TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn test_authority() -> crate::hitl::authority::ApprovalAuthority {
    crate::hitl::authority::ApprovalAuthority::new(Some(TEST_TOKEN.into()), true)
}

/// A waiting `bash` call, and the hash a surface that showed it sends back.
fn waiting(tx: oneshot::Sender<HitlDecision>) -> (crate::hitl::WaitingApproval, String) {
    let call = json!({"tool_name": "bash", "tool_input": {"command": "ls"}});
    (
        crate::hitl::WaitingApproval::new(tx, &call),
        mur_common::hitl::shown::of_call(&call),
    )
}

#[tokio::test]
async fn hitl_respond_resolves_pending() {
    let pending: crate::hitl::HitlApprovals = Default::default();
    let (tx, rx) = oneshot::channel::<HitlDecision>();
    let (w, shown) = waiting(tx);
    pending.lock().await.insert("test-id".to_string(), w);

    let handler = HitlRespondHandler {
        reviewer: None,
        pending_approvals: pending.clone(),
        authority: test_authority(),
        shim_trust: Default::default(),
        parking: Default::default(),
    };
    let result = handler
        .handle(
            Some(json!({"hitl_id": "test-id", "allow": true, "reason": "looks good", "shown_hash": shown})),
            &crate::protocol::a2a_server::RequestContext::proven(),
        )
        .await;
    assert!(result.is_ok());

    let decision = rx.await.expect("sender dropped");
    assert!(decision.allow);
    assert_eq!(decision.reason.as_deref(), Some("looks good"));
}

#[tokio::test]
async fn hitl_respond_after_timeout_reports_approval_expired() {
    // A decision arriving after the gate timed out (entry removed) must
    // surface as a clear "approval expired" error with its own code —
    // NOT the cryptic generic TaskNotFound (-32000) it used to be.
    let pending: crate::hitl::HitlApprovals = Default::default();
    let handler = HitlRespondHandler {
        reviewer: None,
        pending_approvals: pending.clone(),
        authority: test_authority(),
        shim_trust: Default::default(),
        parking: Default::default(),
    };
    let err = handler
        .handle(
            Some(json!({"hitl_id": "long-gone", "allow": true})),
            &crate::protocol::a2a_server::RequestContext::proven(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(mur_common::WireVersion::Legacy), -32012);
    let msg = err.to_string();
    assert!(msg.contains("approval expired"), "{msg}");
    assert!(msg.contains("auto-denied at timeout"), "{msg}");
}

#[tokio::test]
async fn hitl_respond_no_reason() {
    let pending: crate::hitl::HitlApprovals = Default::default();
    let (tx, rx) = oneshot::channel::<HitlDecision>();
    let (w, _) = waiting(tx);
    pending.lock().await.insert("test-id".to_string(), w);

    let handler = HitlRespondHandler {
        reviewer: None,
        pending_approvals: pending.clone(),
        authority: test_authority(),
        shim_trust: Default::default(),
        parking: Default::default(),
    };
    let result = handler
        .handle(
            Some(json!({"hitl_id": "test-id", "allow": false})),
            &crate::protocol::a2a_server::RequestContext::none(),
        )
        .await;
    assert!(result.is_ok());

    let decision = rx.await.expect("sender dropped");
    assert!(!decision.allow);
    assert!(decision.reason.is_none());
}

#[tokio::test]
async fn hitl_respond_unknown_id_returns_error() {
    let pending: crate::hitl::HitlApprovals = Default::default();
    let handler = HitlRespondHandler {
        reviewer: None,
        pending_approvals: pending.clone(),
        authority: test_authority(),
        shim_trust: Default::default(),
        parking: Default::default(),
    };
    let result = handler
        .handle(
            Some(json!({"hitl_id": "no-such-id", "allow": false})),
            &crate::protocol::a2a_server::RequestContext::none(),
        )
        .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn hitl_timeout_auto_denies() {
    let pending: crate::hitl::HitlApprovals = Default::default();
    let (tx, rx) = oneshot::channel::<HitlDecision>();
    pending
        .lock()
        .await
        .insert("timeout-id".to_string(), waiting(tx).0);

    let decision = tokio::time::timeout(Duration::from_millis(100), rx).await;
    assert!(decision.is_err(), "should have timed out");
}

/// §6: a profile with the old caps starts, warns once per key, and the
/// value has no effect (the runner no longer has a setter to receive it).
#[test]
fn stale_caps_warn_once_and_name_the_replacement() {
    let mut h = mur_common::agent::HitlConfig::default();
    assert!(super::stale_cap_warnings(&h).is_empty());
    h.max_iterations = Some(800);
    h.max_tokens = Some(1_000_000);
    let w = super::stale_cap_warnings(&h);
    assert_eq!(w.len(), 2, "{w:?}");
    assert!(
        w[0].contains("hitl.max_iterations: 800") && w[0].contains("IGNORED since 2.79"),
        "{}",
        w[0]
    );
    assert!(
        w[1].contains("hitl.max_tokens") && w[1].contains("mur limits"),
        "{}",
        w[1]
    );
}

/// Two windows show one prompt. The second answer is told what the first one
/// decided, never "auto-denied at timeout", and `hitl/pending` carries it.
#[tokio::test]
async fn a_second_answer_is_told_the_first_decision() {
    for allow in [true, false] {
        let pending: crate::hitl::HitlApprovals = Default::default();
        let (tx, rx) = oneshot::channel::<HitlDecision>();
        let (w, shown) = waiting(tx);
        pending.lock().await.insert("h1".to_string(), w);
        let parking = crate::hitl::parked::Parking::default();
        let handler = HitlRespondHandler {
            reviewer: None,
            pending_approvals: pending,
            authority: test_authority(),
            shim_trust: Default::default(),
            parking: parking.clone(),
        };
        let ctx = crate::protocol::a2a_server::RequestContext::proven();
        let say = |allow: bool| Some(json!({"hitl_id": "h1", "allow": allow, "shown_hash": shown}));
        handler.handle(say(allow), &ctx).await.unwrap();
        assert_eq!(rx.await.unwrap().allow, allow);

        let err = handler.handle(say(!allow), &ctx).await.unwrap_err();
        assert_eq!(err.code(mur_common::WireVersion::Legacy), -32014);
        let word = crate::hitl::verdict_word(allow);
        assert_eq!(
            err.to_string(),
            format!("approval already answered: {word}")
        );

        let listed = crate::protocol::methods::hitl_pending::HitlPendingHandler::new(parking)
            .handle(None, &ctx)
            .await
            .unwrap();
        assert_eq!(
            listed["answered"],
            json!([{ "hitl_id": "h1", "allow": allow }]),
            "the first decision stands"
        );
    }
}

/// A batch is waited on in order, so the gate reaches a later call only after
/// the earlier ones settle. A later call answered first must leave the waiting
/// list at once, or `/approve` counts it as still open.
#[tokio::test]
async fn a_call_answered_out_of_order_leaves_the_waiting_list_at_once() {
    let pending: crate::hitl::HitlApprovals = Default::default();
    let parking = crate::hitl::parked::Parking::default();
    let now = chrono::Utc::now();
    let mut waits = Vec::new();
    let mut shown = String::new();
    for id in ["first", "second"] {
        let (tx, rx) = oneshot::channel::<HitlDecision>();
        let (w, s) = waiting(tx);
        pending.lock().await.insert(id.to_string(), w);
        parking.park(crate::hitl::parked::ParkedCall {
            hitl_id: id.into(),
            task_id: "t".into(),
            tool_name: "bash".into(),
            label: "bash: ls".into(),
            parked_at: now,
            expires_at: now + chrono::Duration::hours(1),
            channel_id: None,
            detail: None,
        });
        waits.push(rx);
        shown = s;
    }
    let handler = HitlRespondHandler {
        reviewer: None,
        pending_approvals: pending,
        authority: test_authority(),
        shim_trust: Default::default(),
        parking: parking.clone(),
    };

    handler
        .handle(
            Some(json!({"hitl_id": "second", "allow": true, "shown_hash": shown})),
            &crate::protocol::a2a_server::RequestContext::proven(),
        )
        .await
        .expect("answered");

    let listed: Vec<_> = parking.list().into_iter().map(|c| c.hitl_id).collect();
    assert_eq!(listed, ["first"], "only the unanswered call still waits");
    assert_eq!(parking.answer_of("second"), Some(true));
}
