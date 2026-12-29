//! The circuit breaker's record (reviewer spec §8): a signed audit-only `Note`
//! that switches one reviewer model off for one agent. Nothing clears it.

use serde::{Deserialize, Serialize};

pub const BREAKER_PAYLOAD_KEY: &str = "hitl_reviewer_breaker_tripped";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BreakerTrigger {
    /// The user undid a release.
    UserUndo,
    /// A human denied a call the reviewer said did not match the request.
    HumanDeniedMismatch,
    /// A human denied a call the reviewer would have allowed.
    HumanDeniedWouldAllow,
    ConsecutiveFailures,
    /// The decision log was replaced. The old one may have held a trip, so
    /// this applies to every model.
    LogReplaced,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HitlReviewerBreakerTripped {
    pub agent: String,
    pub reviewer_model: String,
    /// The conversation's channel id. Audit only: a trip outlives it.
    #[serde(default)]
    pub session_id: String,
    pub trigger: BreakerTrigger,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hitl_id: Option<String>,
}

impl HitlReviewerBreakerTripped {
    pub fn to_payload(&self) -> serde_json::Value {
        serde_json::json!({ BREAKER_PAYLOAD_KEY: self })
    }

    pub fn from_payload(p: &serde_json::Value) -> Option<Self> {
        serde_json::from_value(p.get(BREAKER_PAYLOAD_KEY)?.clone()).ok()
    }

    /// The trip a log that replaces an earlier one starts with.
    pub fn log_replaced(agent: &str) -> Self {
        Self {
            agent: agent.into(),
            reviewer_model: String::new(),
            session_id: String::new(),
            trigger: BreakerTrigger::LogReplaced,
            hitl_id: None,
        }
    }

    pub fn applies_to(&self, agent: &str, model: &str) -> bool {
        self.agent == agent
            && (self.reviewer_model == model || self.trigger == BreakerTrigger::LogReplaced)
    }
}
