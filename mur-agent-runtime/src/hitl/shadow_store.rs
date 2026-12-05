//! Spec §9: a shadow verdict is a separate audit-only `Note`, never a
//! `HitlResponse`, written under its own idempotency key. `live_decisions`
//! folds `HitlResponse` rows and revocation notes only, so this row can never
//! become a remembered decision that `recall` replays.
//!
//! A child of `store` so it signs with the store's own identity, channel and
//! key version without widening any of them.

use anyhow::Result;
use mur_common::channel::{ChannelActor, EventKind};
use mur_common::hitl::reviewer::{HitlShadowSkip, HitlShadowVerdict};

use super::ChannelDecisionStore;

/// Idempotency-key prefix of a shadow note; the suffix is the `hitl_id`.
pub const SHADOW_KEY_PREFIX: &str = "hitl-shadow:";

impl ChannelDecisionStore {
    pub fn record_shadow(&self, v: &HitlShadowVerdict) -> Result<()> {
        self.record_shadow_note(&v.hitl_id, v.to_payload())
    }

    /// Shadow-skip spec §5: the same key as a verdict, so a gate has one
    /// record in the log whichever kind it is.
    pub fn record_shadow_skip(&self, s: &HitlShadowSkip) -> Result<()> {
        self.record_shadow_note(&s.hitl_id, s.to_payload())
    }

    fn record_shadow_note(&self, hitl_id: &str, payload: serde_json::Value) -> Result<()> {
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
            payload,
            Some(format!("{SHADOW_KEY_PREFIX}{hitl_id}")),
        )?;
        Ok(())
    }
}
