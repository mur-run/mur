//! Reviewer releases of the open turns, by `hitl_id` (reviewer spec §6).
//! Unlike `ReviewerRegistry` nothing here is taken: undo and the close of the
//! track both read it. Dropped with the turn's track.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseEntry {
    pub turn: String,
    pub track_path: PathBuf,
    pub snapshot_id: String,
}

#[derive(Default)]
pub struct ReleaseMap {
    entries: Mutex<HashMap<String, ReleaseEntry>>,
}

impl ReleaseMap {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, ReleaseEntry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Call only after the checkpoint is on disk.
    pub fn record(&self, hitl_id: &str, e: ReleaseEntry) {
        self.lock().insert(hitl_id.to_string(), e);
    }

    pub fn get(&self, hitl_id: &str) -> Option<ReleaseEntry> {
        self.lock().get(hitl_id).cloned()
    }

    pub fn turn_had_release(&self, turn: &str) -> bool {
        self.lock().values().any(|e| e.turn == turn)
    }

    pub fn drop_turn(&self, turn: &str) {
        self.lock().retain(|_, e| e.turn != turn);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_stay_until_their_turn_is_dropped() {
        let m = ReleaseMap::default();
        for (id, turn) in [("a", "t1"), ("b", "t1"), ("c", "t2")] {
            m.record(
                id,
                ReleaseEntry {
                    turn: turn.into(),
                    track_path: "/t".into(),
                    snapshot_id: id.into(),
                },
            );
        }
        assert_eq!(m.get("a"), m.get("a"), "reading does not take");
        m.drop_turn("t1");
        assert!(m.get("a").is_none() && m.get("b").is_none());
        assert!(!m.turn_had_release("t1") && m.turn_had_release("t2"));
    }
}
