//! Which undo still works for a reviewer release (reviewer spec §6). The CLI
//! list and `hitl/undo` both ask here, so neither names one that cannot run.

use std::path::{Path, PathBuf};

use mur_common::hitl::reviewer::ReviewerVerdict;
use mur_track::UndoStore;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoRoute {
    /// The turn is open: its own checkpoint restores it.
    Release,
    /// The turn was applied to the project and has an undo.
    Turn(String),
    /// The turn ended without an undo, so its track was kept, not applied.
    Kept {
        track: PathBuf,
        /// The files the released call deleted.
        deleted: Option<PathBuf>,
    },
    /// Neither an undo nor the track is left.
    Gone,
}

/// `verdict` is the release's signed one. A row from before the track was
/// recorded, with no turn undo, still reads as `Release`.
pub fn undo_route(agent_home: &Path, hitl_id: &str, verdict: &ReviewerVerdict) -> UndoRoute {
    if let Some(turn) = &verdict.turn
        && UndoStore::new(agent_home)
            .load(turn)
            .is_ok_and(|m| m.is_some())
    {
        return UndoRoute::Turn(turn.clone());
    }
    let Some(path) = verdict.track_path() else {
        return UndoRoute::Release;
    };
    match crate::tools::guarded::open_track(&path) {
        Ok(t) if t.is_open() => UndoRoute::Release,
        Ok(t) => UndoRoute::Kept {
            deleted: t.checkpoint_files(hitl_id),
            track: path,
        },
        Err(_) => UndoRoute::Gone,
    }
}

impl UndoRoute {
    /// The command to run, if one works.
    pub fn command(&self, agent: &str, hitl_id: &str) -> Option<String> {
        match self {
            Self::Release => Some(format!("mur agent hitl {agent} undo {hitl_id}")),
            Self::Turn(turn) => Some(format!("mur agent turn undo {agent} {turn}")),
            Self::Kept { .. } | Self::Gone => None,
        }
    }

    /// Why no command works, and where the files are.
    pub fn note(&self) -> Option<String> {
        match self {
            Self::Release | Self::Turn(_) => None,
            Self::Kept { track, deleted } => {
                let mut out = format!(
                    "the turn ended without an undo and was not applied to the project; its work \
                     is in {}",
                    track.display()
                );
                if let Some(d) = deleted {
                    out += &format!(", and the files this call deleted are in {}", d.display());
                }
                Some(out + "; copy what you need, a later cleanup removes both")
            }
            Self::Gone => Some("no undo was saved and the turn's track is gone".into()),
        }
    }
}
