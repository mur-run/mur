//! #2712: moving a running attended turn to the background.
//!
//! An attended turn's approvals time out after `hitl.timeout_secs` because
//! someone is presumed to be watching. Once the user sends the turn to the
//! background nobody is, so [`crate::hitl::parked::Parking`] marks the turn
//! and the gate parks an undecided call for a human instead (see
//! `tools/guarded.rs`). Nothing here decides an approval.

use super::TaskRunner;
use crate::protocol::a2a_server::HandlerError;

impl TaskRunner {
    /// Move a running turn to the background (`true`) or back to the
    /// foreground (`false`). Errors with `TaskNotFound` when no such turn is
    /// running, so a stale id never silently does nothing.
    pub async fn set_turn_background(
        &self,
        task_id: &str,
        background: bool,
    ) -> Result<(), HandlerError> {
        if !self.approval_sinks.lock().await.contains_key(task_id) {
            return Err(HandlerError::TaskNotFound(task_id.to_string()));
        }
        self.parking().set_background(task_id, background);
        // The turn may have ended between the check and the write; its window
        // is closed by then, so the flag would otherwise outlive it.
        if background && !self.approval_sinks.lock().await.contains_key(task_id) {
            self.parking().set_background(task_id, false);
            return Err(HandlerError::TaskNotFound(task_id.to_string()));
        }
        Ok(())
    }
}
