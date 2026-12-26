//! The runner's reviewer handles: the registry the gate fills, the releases of
//! the open turns, and where a release is signed.

use std::sync::Arc;

use super::TaskRunner;
use crate::hitl::release_map::ReleaseMap;
use crate::hitl::reviewer_registry::ReviewerRegistry;
use crate::hitl::store::ChannelDecisionStore;

impl TaskRunner {
    /// What `hitl/shadow_verdict` reads (spec §9). Shared with the gate.
    pub fn reviewer_registry(&self) -> Arc<ReviewerRegistry> {
        self.reviewer_registry.clone()
    }

    /// The reviewer releases of the open turns (`hitl/undo`).
    pub fn releases(&self) -> Arc<ReleaseMap> {
        self.releases.clone()
    }

    /// Where reviewer releases are signed; set once by the supervisor. Unset,
    /// every release goes to the human.
    pub fn set_release_store(&self, store: Arc<ChannelDecisionStore>) {
        let _ = self.release_store.set(store);
    }

    /// Swap in a registry the caller also holds (tests).
    pub fn with_reviewer_registry(mut self, r: Arc<ReviewerRegistry>) -> Self {
        self.reviewer_registry = r;
        self
    }
}
