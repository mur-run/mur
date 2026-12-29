//! Which channel holds an agent's decision log, and what a log that replaces
//! an earlier one starts with. A child of `store` like `shadow_store`.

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
        let never_written =
            pointer.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) && !self.has_seal()?;
        self.start_channel(!never_written)
    }

    fn marker(&self) -> PathBuf {
        self.mur_home
            .join("agents")
            .join(&self.agent)
            .join(HITL_CHANNEL_FILE)
    }

    fn has_seal(&self) -> Result<bool> {
        let dir = integrity::heads_dir(&self.mur_home, &self.agent);
        match std::fs::read_dir(&dir) {
            Ok(mut entries) => Ok(entries.next().is_some()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).with_context(|| format!("read {}", dir.display())),
        }
    }

    /// Create a decision channel and point the agent at it. One that replaces
    /// an earlier log opens with a reviewer trip, because the old log may have
    /// held one. The pointer moves last, so a crash leaves the old state.
    pub(super) fn start_channel(&self, replaces: bool) -> Result<String> {
        let svc = self.sealing_service()?;
        let ch = svc.create_for_agent(&self.agent, mur_channel::service::ChannelOwner::Legacy)?;
        if replaces {
            let trip = HitlReviewerBreakerTripped::log_replaced(&self.agent);
            self.append_trip(&svc, &ch.id, &trip)?;
        }
        let marker = self.marker();
        if let Some(dir) = marker.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&marker, &ch.id).context("record the hitl channel id")?;
        Ok(ch.id)
    }
}
