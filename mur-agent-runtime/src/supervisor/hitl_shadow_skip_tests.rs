//! Shadow-skip spec §10, handler layer: `hitl/shadow_skip` writes one
//! audit note per gate, under the verdict's key, with the gate's own reason
//! for an excluded call and the CLI's for an eligible one.

use mur_common::channel::EventKind;
use mur_common::hitl::reviewer::{IneligibleReason, SHADOW_SKIP_PAYLOAD_KEY};
use serde_json::{Value, json};

use super::hitl_shadow_tests::{HASH, Rig, TOKEN, call as verdict, events, params, rig};
use crate::hitl::authority::ApprovalAuthority;
use crate::hitl::batch::ReviewerTriage;
use crate::hitl::store::SHADOW_KEY_PREFIX;
use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};
use crate::protocol::methods::hitl_shadow_skip::HitlShadowSkipHandler;

/// `h1` is eligible (from `rig`); `n1` is excluded as a compound command.
fn skip_rig() -> (Rig, HitlShadowSkipHandler) {
    let r = rig();
    r.registry.insert(
        "n1",
        "hash-n1",
        &ReviewerTriage::NotEligible(IneligibleReason::UnparsedCommand, None),
    );
    let h = HitlShadowSkipHandler::new(
        r.store.clone(),
        r.registry.clone(),
        ApprovalAuthority::new(Some(TOKEN.into()), true),
    );
    (r, h)
}

fn skip_params(id: &str, reason: Option<&str>, token: Option<&str>) -> Value {
    let mut p = json!({ "hitl_id": id });
    if let Some(r) = reason {
        p["reason"] = json!(r);
    }
    if let Some(t) = token {
        p[mur_common::hitl::approval_token::PARAM] = json!(t);
    }
    p
}

async fn skip(h: &HitlShadowSkipHandler, p: Value) -> Result<Value, HandlerError> {
    h.handle(Some(p), &RequestContext::none()).await
}

#[tokio::test]
async fn shadow_skip_needs_the_approval_token() {
    let (r, h) = skip_rig();
    let e = skip(&h, skip_params("n1", None, None)).await.unwrap_err();
    assert!(matches!(e, HandlerError::ApprovalRefused(_)), "{e:?}");
    let e = skip(&h, skip_params("n1", None, Some(&"0".repeat(64))))
        .await
        .unwrap_err();
    assert!(matches!(e, HandlerError::ApprovalRefused(_)), "{e:?}");
    assert!(events(&r).1.is_empty());
}

#[tokio::test]
async fn not_eligible_records_the_gates_reason_and_ignores_params() {
    let (r, h) = skip_rig();
    let mut p = skip_params("n1", Some("model_timeout"), Some(TOKEN));
    p["action_hash"] = json!("forged-by-caller");
    assert_eq!(skip(&h, p).await.unwrap(), json!({ "recorded": true }));
    let (_, ev) = events(&r);
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].kind, EventKind::Note);
    assert_eq!(
        ev[0].idempotency_key.as_deref(),
        Some(format!("{SHADOW_KEY_PREFIX}n1").as_str()),
        "the verdict's key"
    );
    let note = &ev[0].payload[SHADOW_SKIP_PAYLOAD_KEY];
    assert_eq!(note["stage"], "not_eligible");
    assert_eq!(
        note["reason"], "unparsed_command",
        "the gate's, not params'"
    );
    assert_eq!(note["action_hash"], "hash-n1");
}

#[tokio::test]
async fn the_gates_detail_reaches_the_stored_note() {
    let (r, h) = skip_rig();
    r.registry.insert(
        "n2",
        "hash-n2",
        &ReviewerTriage::NotEligible(
            IneligibleReason::UnparsedCommand,
            Some("segment_head:cd".into()),
        ),
    );
    skip(&h, skip_params("n2", None, Some(TOKEN)))
        .await
        .unwrap();
    skip(&h, skip_params("n1", None, Some(TOKEN)))
        .await
        .unwrap();
    let (_, ev) = events(&r);
    assert_eq!(ev.len(), 2);
    let with = &ev[0].payload[SHADOW_SKIP_PAYLOAD_KEY];
    assert_eq!(with["action_hash"], "hash-n2");
    assert_eq!(with["detail"], "segment_head:cd");
    let without = &ev[1].payload[SHADOW_SKIP_PAYLOAD_KEY];
    assert!(without.get("detail").is_none(), "None writes no key");
}

#[tokio::test]
async fn eligible_needs_a_reason_and_a_missing_one_spends_nothing() {
    let (r, h) = skip_rig();
    let e = skip(&h, skip_params("h1", None, Some(TOKEN)))
        .await
        .unwrap_err();
    assert!(matches!(e, HandlerError::InvalidParams(_)), "{e:?}");
    let e = skip(&h, skip_params("h1", Some("not_a_code"), Some(TOKEN)))
        .await
        .unwrap_err();
    assert!(matches!(e, HandlerError::InvalidParams(_)), "{e:?}");
    assert!(events(&r).1.is_empty());
    skip(&h, skip_params("h1", Some("untrusted_origin"), Some(TOKEN)))
        .await
        .unwrap();
    let (_, ev) = events(&r);
    let note = &ev[0].payload[SHADOW_SKIP_PAYLOAD_KEY];
    assert_eq!(note["stage"], "skipped");
    assert_eq!(note["reason"], "untrusted_origin");
    assert_eq!(note["action_hash"], HASH);
}

#[tokio::test]
async fn one_record_per_gate_across_both_methods() {
    let (r, h) = skip_rig();
    skip(&h, skip_params("h1", Some("model_error"), Some(TOKEN)))
        .await
        .unwrap();
    assert_eq!(
        skip(&h, skip_params("h1", Some("model_error"), Some(TOKEN)))
            .await
            .unwrap(),
        json!({ "recorded": false })
    );
    assert_eq!(
        verdict(&r, params("h1", Some(TOKEN))).await.unwrap(),
        json!({ "recorded": false }),
        "a verdict after a skip is not recorded"
    );
    assert_eq!(events(&r).1.len(), 1);
}

#[tokio::test]
async fn a_verdict_is_refused_for_an_excluded_call_and_keeps_it() {
    let (r, h) = skip_rig();
    let e = verdict(&r, params("n1", Some(TOKEN))).await.unwrap_err();
    assert!(matches!(e, HandlerError::InvalidParams(_)), "{e:?}");
    assert_eq!(
        skip(&h, skip_params("n1", None, Some(TOKEN)))
            .await
            .unwrap(),
        json!({ "recorded": true }),
        "the refused verdict did not spend the gate's record"
    );
}

#[tokio::test]
async fn an_unknown_id_is_refused() {
    let (r, h) = skip_rig();
    let e = skip(&h, skip_params("zz", Some("no_model"), Some(TOKEN)))
        .await
        .unwrap_err();
    assert!(matches!(e, HandlerError::InvalidParams(_)), "{e:?}");
    assert!(events(&r).1.is_empty());
}
