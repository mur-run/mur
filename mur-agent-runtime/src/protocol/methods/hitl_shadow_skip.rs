//! A2A method `hitl/shadow_skip` (shadow-skip spec §6.3): the TUI records
//! that an in-scope gate got no shadow verdict, and why.
//!
//! Same contract as `hitl/shadow_verdict`: audit-only `Note`, approval-token
//! holder only, and everything about the call comes from the registry. For a
//! call the gate excluded, the reason is the gate's; a `reason` in params is
//! ignored. For an eligible call, the CLI names why it did not judge it.

use std::sync::Arc;

use async_trait::async_trait;
use mur_common::hitl::reviewer::{HitlShadowSkip, ShadowOutcome, SkipReason};
use serde::Deserialize;
use serde_json::{Value, json};

use super::hitl_shadow::check_token;
use crate::hitl::authority::ApprovalAuthority;
use crate::hitl::reviewer_registry::{Peek, Registered, ReviewerRegistry};
use crate::hitl::store::ChannelDecisionStore;
use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};

#[derive(Deserialize)]
struct Params {
    hitl_id: String,
    #[serde(default)]
    reason: Option<SkipReason>,
}

pub struct HitlShadowSkipHandler {
    store: Arc<ChannelDecisionStore>,
    registry: Arc<ReviewerRegistry>,
    authority: ApprovalAuthority,
}

impl HitlShadowSkipHandler {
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

#[async_trait]
impl MethodHandler for HitlShadowSkipHandler {
    async fn handle(&self, p: Option<Value>, _c: &RequestContext) -> Result<Value, HandlerError> {
        let p = check_token(&self.authority, p)?;
        let q: Params =
            serde_json::from_value(p).map_err(|e| HandlerError::InvalidParams(e.to_string()))?;
        // Read the kind before taking: a request that is wrong for this kind
        // must not use up the gate's one record.
        match self.registry.peek(&q.hitl_id) {
            Peek::Spent => return Ok(json!({ "recorded": false })),
            Peek::Unknown => {
                return Err(HandlerError::InvalidParams("not a registered call".into()));
            }
            Peek::Eligible if q.reason.is_none() => {
                return Err(HandlerError::InvalidParams(
                    "reason is required for a reviewer-eligible call".into(),
                ));
            }
            Peek::Eligible | Peek::NotEligible => {}
        }
        let Some((action_hash, reg)) = self.registry.take_any(&q.hitl_id) else {
            // Taken between peek and take by a concurrent request.
            return Ok(json!({ "recorded": false }));
        };
        let (outcome, detail) = match reg {
            Registered::NotEligible(r, d) => (ShadowOutcome::NotEligible(r), d),
            Registered::Eligible(_) => match q.reason {
                Some(r) => (ShadowOutcome::Skipped(r), None),
                // Peeked as eligible with a reason; a concurrent insert under
                // the same id is the only way here. Record nothing.
                None => return Ok(json!({ "recorded": false })),
            },
        };
        let skip = HitlShadowSkip {
            hitl_id: q.hitl_id,
            action_hash,
            outcome,
            detail,
        };
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.record_shadow_skip(&skip))
            .await
            .map_err(|e| HandlerError::Internal(e.to_string()))?
            .map_err(|e| HandlerError::Internal(e.to_string()))?;
        Ok(json!({ "recorded": true }))
    }
}
