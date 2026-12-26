//! The task ids of turns still running (#3116).
//!
//! A turn's client routes, cancel signal, registry record and usage are all
//! keyed by task id alone. A second turn under the same id would take them
//! over and then remove them, leaving the first without its approvals and
//! steering. So an id is claimed before any of that is touched, and a request
//! naming one that is held is refused.

use super::{TaskOutcome, TaskRunner};
use crate::protocol::a2a_server::HandlerError;
use std::collections::HashSet;
use std::sync::Mutex;

#[derive(Debug, Default)]
pub(super) struct LiveTaskIds {
    held: Mutex<HashSet<String>>,
}

/// Holds a task id until dropped, so a turn whose call is dropped mid-way
/// gives its id back too.
#[derive(Debug)]
#[must_use = "the id is released as soon as this is dropped"]
pub(crate) struct LiveTaskId<'a> {
    ids: &'a LiveTaskIds,
    id: String,
}

/// A turn that ended, still holding its id. What the runner keeps under the
/// id (state, usage) is this turn's only until the id is released, so a reply
/// built from it borrows this.
#[derive(Debug)]
pub(crate) struct EndedTurn<'a> {
    pub(crate) outcome: TaskOutcome,
    _live: LiveTaskId<'a>,
}

impl<'a> LiveTaskId<'a> {
    /// The turn this id was held for ended in `outcome`.
    pub(crate) fn ended(self, outcome: TaskOutcome) -> EndedTurn<'a> {
        EndedTurn {
            outcome,
            _live: self,
        }
    }
}

impl LiveTaskIds {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `None` when a running turn already holds `id`.
    pub(super) fn claim(&self, id: &str) -> Option<LiveTaskId<'_>> {
        self.lock().insert(id.to_string()).then(|| LiveTaskId {
            ids: self,
            id: id.to_string(),
        })
    }
}

impl Drop for LiveTaskId<'_> {
    fn drop(&mut self) {
        self.ids.lock().remove(&self.id);
    }
}

impl TaskRunner {
    /// Claim `id` for a turn a request is starting. Call it before anything
    /// keyed by the id is registered, and hold it until that is all removed.
    pub(crate) fn claim_task_id(&self, id: &str) -> Result<LiveTaskId<'_>, HandlerError> {
        self.live_task_ids
            .claim(id)
            .ok_or_else(|| HandlerError::TaskIdInUse(id.to_string()))
    }
}
