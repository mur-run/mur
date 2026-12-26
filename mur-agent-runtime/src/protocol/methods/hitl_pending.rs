//! A2A method `hitl/pending` (#2085): the approvals a headless turn is
//! waiting on right now, so `mur agent hitl approve` can answer one from
//! another terminal.
//!
//! Read-only. Answering goes through the unchanged `tool/hitl_respond`, whose
//! approval authority (enforcing sandbox + the home's approval token) is what
//! makes an allow a human's — listing a `hitl_id` grants nothing. Entries carry
//! the redacted label only, never tool input. The input is what
//! `hitl/parked_call` is for, one call at a time and only for the owner.

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::hitl::parked::Parking;
use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};

pub struct HitlPendingHandler {
    parking: Parking,
}

impl HitlPendingHandler {
    pub fn new(parking: Parking) -> Self {
        Self { parking }
    }
}

#[async_trait]
impl MethodHandler for HitlPendingHandler {
    async fn handle(&self, _p: Option<Value>, _c: &RequestContext) -> Result<Value, HandlerError> {
        // `pending` is read first: an answer is noted before its call leaves
        // that list, so a call missing here has its answer below.
        let pending = self.parking.list();
        Ok(json!({ "pending": pending, "answered": self.parking.answers() }))
    }
}

/// `hitl/parked_call`: what the call waiting under `hitl_id` would run.
pub struct ParkedCallHandler {
    pub approvals: crate::hitl::HitlApprovals,
    pub authority: crate::hitl::authority::ApprovalAuthority,
}

#[async_trait]
impl MethodHandler for ParkedCallHandler {
    async fn handle(&self, p: Option<Value>, ctx: &RequestContext) -> Result<Value, HandlerError> {
        // Held to an allow's rules: it exists only to give one.
        self.authority
            .check(true, ctx.answer_proof)
            .map_err(|r| HandlerError::ApprovalRefused(r.message()))?;
        let id = p
            .as_ref()
            .and_then(|p| p.get("hitl_id")?.as_str())
            .ok_or_else(|| HandlerError::InvalidParams("missing hitl_id".into()))?;
        match self.approvals.lock().await.get(id) {
            Some(w) => Ok(w.call().clone()),
            None => Err(HandlerError::ApprovalExpired(
                "nothing is waiting under this id any more".into(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hitl::parked::ParkedCall;

    #[tokio::test]
    async fn lists_parked_calls_without_tool_input() {
        let parking = Parking::default();
        let now = chrono::Utc::now();
        parking.park(ParkedCall {
            detail: None,
            hitl_id: "h-1".into(),
            task_id: "t-1".into(),
            tool_name: "bash".into(),
            label: "bash: rm …".into(),
            parked_at: now,
            expires_at: now,
            channel_id: None,
        });
        let v = HitlPendingHandler::new(parking)
            .handle(None, &RequestContext::none())
            .await
            .unwrap();
        let first = &v["pending"][0];
        assert_eq!(first["hitl_id"], "h-1");
        assert_eq!(first["task_id"], "t-1");
        assert!(first.get("tool_input").is_none(), "{v}");
    }
}
