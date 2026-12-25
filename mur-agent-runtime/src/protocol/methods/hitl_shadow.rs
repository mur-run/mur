//! A2A method `hitl/shadow_verdict` (reviewer spec §9): the TUI's shadow
//! reviewer records what it would have decided about a call the runtime
//! marked `reviewer_eligible`.
//!
//! Audit only. The verdict becomes a signed `Note` under its own idempotency
//! key, never a `HitlResponse`, so no gate and no `live_decisions` pass reads
//! it. This handler deliberately holds no `pending_approvals`: Gate B settles
//! on the first answer it gets, so a shadow verdict that could reach the
//! oneshot would be a reviewer release in all but name. The human's answer
//! still arrives through the unchanged `tool/hitl_respond`.
//!
//! Who may write: only the holder of the home's approval token (the TUI), so
//! an agent-spawned process cannot pad the §10 sample. What is written about
//! the call (`action_hash`, sizes, paths) comes from the runtime's registry,
//! never from params; an id the runtime never marked is refused.

use std::sync::Arc;

use async_trait::async_trait;
use mur_common::hitl::reviewer::verdict::MAX_REASON_CHARS;
use mur_common::hitl::reviewer::{BlastRadius, Decision, HitlShadowVerdict, ReviewerVerdict};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::hitl::authority::ApprovalAuthority;
use crate::hitl::reviewer_registry::ReviewerRegistry;
use crate::hitl::store::ChannelDecisionStore;
use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};

/// The reviewer's half of the record. Everything about the call itself is
/// looked up by `hitl_id`.
#[derive(Deserialize)]
struct Params {
    hitl_id: String,
    model_id: String,
    decision: Decision,
    matches_user_request: bool,
    blast_radius: BlastRadius,
    reason: String,
    latency_ms: u32,
}

pub struct HitlShadowHandler {
    store: Arc<ChannelDecisionStore>,
    registry: Arc<ReviewerRegistry>,
    authority: ApprovalAuthority,
}

impl HitlShadowHandler {
    pub fn new(
        store: Arc<ChannelDecisionStore>,
        registry: Arc<ReviewerRegistry>,
        authority: ApprovalAuthority,
    ) -> Self {
        Self {
            store,
            registry,
            authority,
        }
    }
}

/// The shared authority check of both shadow methods: `allow = true`, since
/// writing evidence needs the same credential an approval does, though it
/// approves nothing. Returns the params for parsing.
pub(super) fn check_token(
    authority: &ApprovalAuthority,
    p: Option<Value>,
) -> Result<Value, HandlerError> {
    let p = p.ok_or_else(|| HandlerError::InvalidParams("missing params".into()))?;
    authority
        .check_from(
            true,
            p[mur_common::hitl::approval_token::PARAM].as_str(),
            false,
        )
        .map_err(|r| HandlerError::ApprovalRefused(r.message().to_string()))?;
    Ok(p)
}

fn redact(s: &str) -> String {
    let s = mur_common::redact::redact_secrets(s);
    let s = mur_common::redact::redact_credentials(&s);
    mur_common::redact::redact_home_path(&s).into_owned()
}

#[async_trait]
impl MethodHandler for HitlShadowHandler {
    async fn handle(&self, p: Option<Value>, _c: &RequestContext) -> Result<Value, HandlerError> {
        let p = check_token(&self.authority, p)?;
        // Parsed before the registry entry is taken, so a malformed request
        // cannot use up the call's one verdict.
        let q: Params =
            serde_json::from_value(p).map_err(|e| HandlerError::InvalidParams(e.to_string()))?;
        let Some((action_hash, call)) = self.registry.take_eligible(&q.hitl_id) else {
            if self.registry.spent(&q.hitl_id) {
                return Ok(json!({ "recorded": false }));
            }
            return Err(HandlerError::InvalidParams(
                "not a reviewer-eligible call".into(),
            ));
        };
        let verdict = HitlShadowVerdict {
            hitl_id: q.hitl_id,
            action_hash,
            eligible_bytes: call.bytes,
            paths: call
                .paths
                .iter()
                .map(|p| redact(&p.to_string_lossy()))
                .collect(),
            matches_user_request: q.matches_user_request,
            verdict: ReviewerVerdict {
                model_id: q.model_id,
                decision: q.decision,
                reason: redact(&q.reason).chars().take(MAX_REASON_CHARS).collect(),
                blast_radius: q.blast_radius,
                snapshot_id: None,
                turn: None,
                latency_ms: q.latency_ms,
            },
        };
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.record_shadow(&verdict))
            .await
            .map_err(|e| HandlerError::Internal(e.to_string()))?
            .map_err(|e| HandlerError::Internal(e.to_string()))?;
        Ok(json!({ "recorded": true }))
    }
}
