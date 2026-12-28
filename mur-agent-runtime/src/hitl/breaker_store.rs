//! Reviewer spec §8: the breaker's trips in the decision log. A child of
//! `store` for the same reason as `shadow_store`.

use crate::hitl::integrity;
use anyhow::Result;
use mur_channel::ChannelService;
use mur_common::channel::{ChannelActor, EventKind};
use mur_common::hitl::reviewer::breaker::{BreakerTrigger, HitlReviewerBreakerTripped};

use super::ChannelDecisionStore;

impl ChannelDecisionStore {
    pub fn trip_reviewer(
        &self,
        model: &str,
        session_id: &str,
        trigger: BreakerTrigger,
        hitl_id: Option<&str>,
    ) -> Result<()> {
        let trip = HitlReviewerBreakerTripped {
            agent: self.agent.clone(),
            reviewer_model: model.into(),
            session_id: session_id.into(),
            trigger,
            hitl_id: hitl_id.map(Into::into),
        };
        let svc = self.sealing_service()?;
        let (channel_id, _) = self.writable_channel(&svc)?;
        svc.append_signed(
            &channel_id,
            &self.identity,
            self.key_version,
            ChannelActor::Agent {
                id: self.agent.clone(),
            },
            EventKind::Note,
            trip.to_payload(),
            Some(format!("hitl-breaker:{}", uuid::Uuid::now_v7())),
        )?;
        Ok(())
    }

    /// Whether `model` has a trip on record. A log that cannot be verified is
    /// an error, which callers must read as tripped.
    pub fn reviewer_tripped(&self, model: &str) -> Result<bool> {
        let svc = ChannelService::open(&self.mur_home)?;
        let channel_id = self.channel_id(&svc)?;
        let pubkey = self.identity.verifying_key_bytes();
        let _guard = integrity::read_lock(&self.mur_home, &channel_id);
        integrity::verify(&self.mur_home, &self.agent, &channel_id, &pubkey)?;
        Ok(svc.load_events(&channel_id)?.iter().any(|e| {
            e.kind == EventKind::Note
                && HitlReviewerBreakerTripped::from_payload(&e.payload)
                    .is_some_and(|t| t.applies_to(&self.agent, model))
                && mur_channel::sign::verify_one(&channel_id, e, &pubkey, true)
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn a_trip_outlives_the_session_and_blocks_only_its_model() {
        let tmp = tempfile::tempdir().unwrap();
        let id = Arc::new(mur_common::identity::AgentIdentity::generate());
        let open =
            || ChannelDecisionStore::new(tmp.path().to_path_buf(), "qa".into(), id.clone(), 0);
        assert!(!open().reviewer_tripped("a").unwrap());
        open()
            .trip_reviewer("a", "chan-1", BreakerTrigger::UserUndo, Some("h1"))
            .unwrap();
        assert!(
            open().reviewer_tripped("a").unwrap(),
            "a new process sees it"
        );
        assert!(!open().reviewer_tripped("b").unwrap());
    }
}
