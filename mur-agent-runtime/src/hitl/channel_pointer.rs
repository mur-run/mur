//! Which channel holds an agent's decision log, and what a log that replaces
//! an earlier one starts with. A child of `store` like `shadow_store`.

use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result};
use mur_channel::ChannelService;
use mur_common::agent::HITL_CHANNEL_FILE;
use mur_common::hitl::reviewer::breaker::HitlReviewerBreakerTripped;

use super::ChannelDecisionStore;
use crate::hitl::integrity;

impl ChannelDecisionStore {
    /// The channel decisions live in — created once, then remembered in the
    /// agent's home. Mirrors `scheduler::schedule_channel`: a marker naming a
    /// channel that no longer loads is replaced, not treated as an error.
    pub(super) fn channel_id(&self, svc: &ChannelService) -> Result<String> {
        let marker = self.marker();
        let pointer = std::fs::read_to_string(&marker);
        if let Ok(raw) = &pointer {
            let id = raw.trim();
            if !id.is_empty() && svc.exists(id) {
                return Ok(id.to_string());
            }
        }
        // A pointer, or a seal left by an earlier log, means there was one.
        let never_written = pointer.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            && !integrity::has_seal(&self.mur_home, &self.agent)?;
        self.start_channel(!never_written)
    }

    fn marker(&self) -> PathBuf {
        self.mur_home
            .join("agents")
            .join(&self.agent)
            .join(HITL_CHANNEL_FILE)
    }

    /// Create a decision channel and point the agent at it. One that replaces
    /// an earlier log opens with a reviewer trip, because the old log may have
    /// held one. The pointer moves last and in one step, so a crash
    /// leaves the old state.
    pub(super) fn start_channel(&self, replaces: bool) -> Result<String> {
        let svc = self.sealing_service()?;
        let ch = svc.create_for_agent(&self.agent, mur_channel::service::ChannelOwner::Legacy)?;
        if replaces {
            let trip = HitlReviewerBreakerTripped::log_replaced(&self.agent);
            self.append_trip(&svc, &ch.id, &trip)?;
        }
        self.point_at(&ch.id)
            .context("record the hitl channel id")?;
        Ok(ch.id)
    }

    /// Replace the pointer whole: a reader sees the old id or the new one.
    fn point_at(&self, channel_id: &str) -> Result<()> {
        let marker = self.marker();
        let dir = marker.parent().context("the pointer has no parent")?;
        std::fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(channel_id.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(&marker).map_err(|e| e.error)?;
        Ok(())
    }
}
