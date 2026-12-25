//! Reviewer spec §7: the signed row of a reviewer release. A child of `store`
//! for the same reason as `shadow_store`.

use anyhow::Result;
use mur_common::hitl::HitlResponse;

use super::{ChannelDecisionStore, RecordOutcome};

/// Idempotency-key prefix of a reviewer release; the suffix is the `hitl_id`.
pub const REVIEW_KEY_PREFIX: &str = "hitl-review:";

impl ChannelDecisionStore {
    /// `record_checked` under the release's own key: append dedups on the key
    /// alone, so sharing `chat-hitl:` would drop a human's later answer to the
    /// same `hitl_id`.
    pub fn record_review_checked(&self, resp: &HitlResponse) -> Result<RecordOutcome> {
        self.record_keyed(resp, format!("{REVIEW_KEY_PREFIX}{}", resp.hitl_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hitl::store::{DecisionStore, Settled};
    use mur_common::hitl::surface::{CLI_SURFACE, REVIEWER_SURFACE};
    use std::sync::Arc;

    fn resp(allow: bool, surface: &str) -> HitlResponse {
        HitlResponse {
            hitl_id: "a".into(),
            action_hash: "h1".into(),
            allow,
            reason: String::new(),
            surface: surface.into(),
            issued_at: Some(chrono::Utc::now()),
            label: None,
            reviewer_verdict: None,
        }
    }

    #[tokio::test]
    async fn a_release_is_not_remembered_and_leaves_room_for_the_human() {
        let tmp = tempfile::tempdir().unwrap();
        let id = Arc::new(mur_common::identity::AgentIdentity::generate());
        let s = ChannelDecisionStore::new(tmp.path().to_path_buf(), "qa".into(), id, 0);
        s.record_review_checked(&resp(true, REVIEWER_SURFACE))
            .unwrap();
        assert_eq!(s.lookup("h1").await, None);
        s.record(resp(false, CLI_SURFACE)).await;
        assert_eq!(s.lookup("h1").await, Some(Settled::Deny));
    }
}
