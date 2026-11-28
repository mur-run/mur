//! Spec §9: a shadow verdict is a separate audit-only `Note`, never a
//! `HitlResponse`, written under its own idempotency key. `live_decisions`
//! folds `HitlResponse` rows and revocation notes only, so this row can never
//! become a remembered decision that `recall` replays.
//!
//! A child of `store` so it signs with the store's own identity, channel and
//! key version without widening any of them.

use anyhow::Result;
use mur_common::channel::{ChannelActor, EventKind};
use mur_common::hitl::reviewer::HitlShadowVerdict;

use super::ChannelDecisionStore;

/// Idempotency-key prefix of a shadow note; the suffix is the `hitl_id`.
pub const SHADOW_KEY_PREFIX: &str = "hitl-shadow:";

impl ChannelDecisionStore {
    pub fn record_shadow(&self, v: &HitlShadowVerdict) -> Result<()> {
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
            v.to_payload(),
            Some(format!("{SHADOW_KEY_PREFIX}{}", v.hitl_id)),
        )?;
        Ok(())
    }
}
