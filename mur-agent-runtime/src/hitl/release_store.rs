//! Reviewer spec §7: the signed row of a reviewer release. A child of `store`
//! for the same reason as `shadow_store`.

use crate::hitl::integrity;
use anyhow::Result;
use mur_channel::ChannelService;
use mur_common::channel::EventKind;
use mur_common::hitl::HitlResponse;
use mur_common::hitl::reviewer::ReviewerVerdict;
use mur_common::hitl::surface::REVIEWER_SURFACE;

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

    pub fn agent(&self) -> &str {
        &self.agent
    }

    pub fn agent_home(&self) -> std::path::PathBuf {
        self.mur_home.join("agents").join(&self.agent)
    }

    /// The verdict of the release `hitl_id`, from its signed row.
    pub fn release(&self, hitl_id: &str) -> Result<Option<ReviewerVerdict>> {
        let svc = ChannelService::open(&self.mur_home)?;
        let channel_id = self.channel_id(&svc)?;
        let pubkey = self.identity.verifying_key_bytes();
        let _guard = integrity::read_lock(&self.mur_home, &channel_id);
        integrity::verify(&self.mur_home, &self.agent, &channel_id, &pubkey)?;
        Ok(svc
            .load_events(&channel_id)?
            .iter()
            .filter(|e| e.kind == EventKind::HitlResponse)
            .filter(|e| mur_channel::sign::verify_one(&channel_id, e, &pubkey, true))
            .filter_map(|e| serde_json::from_value::<HitlResponse>(e.payload.clone()).ok())
            .find(|r| r.hitl_id == hitl_id && r.surface == REVIEWER_SURFACE)
            .and_then(|r| r.reviewer_verdict))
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
