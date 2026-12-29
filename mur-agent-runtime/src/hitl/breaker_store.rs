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
        self.append_trip(&svc, &channel_id, &trip)
    }

    /// `svc` must be a [`Self::sealing_service`].
    pub(super) fn append_trip(
        &self,
        svc: &ChannelService,
        channel_id: &str,
        trip: &HitlReviewerBreakerTripped,
    ) -> Result<()> {
        svc.append_signed(
            channel_id,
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
    use mur_common::agent::HITL_CHANNEL_FILE;
    use std::path::Path;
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

    /// Every way the log can be replaced loses whatever trip it held, so the
    /// new one must read as tripped, for every model.
    #[test]
    fn a_replaced_log_reads_as_tripped() {
        type Damage = fn(&Path, &str);
        let cases: [(&str, Damage); 4] = [
            ("trip line deleted", |home, ch| {
                let log = mur_channel::ChannelStore::new(home)
                    .events_path(ch)
                    .unwrap();
                std::fs::write(log, "").unwrap();
            }),
            ("channel deleted", |home, ch| {
                let log = mur_channel::ChannelStore::new(home)
                    .events_path(ch)
                    .unwrap();
                std::fs::remove_dir_all(log.parent().unwrap()).unwrap();
            }),
            ("pointer emptied", |home, _| {
                std::fs::write(home.join("agents/qa").join(HITL_CHANNEL_FILE), "").unwrap();
            }),
            ("pointer deleted", |home, _| {
                std::fs::remove_file(home.join("agents/qa").join(HITL_CHANNEL_FILE)).unwrap();
            }),
        ];
        for (name, damage) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let s = ChannelDecisionStore::new(
                tmp.path().to_path_buf(),
                "qa".into(),
                Arc::new(mur_common::identity::AgentIdentity::generate()),
                0,
            );
            s.trip_reviewer("a", "", BreakerTrigger::UserUndo, None)
                .unwrap();
            let marker = tmp.path().join("agents/qa").join(HITL_CHANNEL_FILE);
            let ch = std::fs::read_to_string(marker).unwrap();
            damage(tmp.path(), ch.trim());
            // An unrelated write is what starts the new log.
            s.trip_reviewer("unrelated", "", BreakerTrigger::UserUndo, None)
                .unwrap();
            assert!(s.reviewer_tripped("a").unwrap(), "{name}");
            assert!(s.reviewer_tripped("b").unwrap(), "{name}: any model");
        }
    }

    /// A new agent key cannot verify the old log, so the log is replaced.
    #[test]
    fn a_trip_outlives_a_rekey() {
        let tmp = tempfile::tempdir().unwrap();
        let open = || {
            let id = Arc::new(mur_common::identity::AgentIdentity::generate());
            ChannelDecisionStore::new(tmp.path().to_path_buf(), "qa".into(), id, 0)
        };
        open()
            .trip_reviewer("a", "", BreakerTrigger::UserUndo, None)
            .unwrap();
        let rekeyed = open();
        assert!(rekeyed.reviewer_tripped("a").is_err(), "read as tripped");
        rekeyed
            .trip_reviewer("unrelated", "", BreakerTrigger::UserUndo, None)
            .unwrap();
        assert!(rekeyed.reviewer_tripped("a").unwrap());
    }
}
