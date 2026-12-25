//! Closing a turn track: snapshot for undo, promote to the project, record
//! the outcome in the ledger, destroy the worktree.

use super::turn_track::{remove_turn_target_in_background, track_dir_name, turn_target_dirs_of};
use mur_track::{TurnTrack, UndoStore};

/// Snapshot the before-bytes, promote the track to the project, record what
/// moved (project-relative) in the ledger, destroy the track. A failed
/// promote keeps the track on disk and says so in the ledger rather than
/// losing work; a failed destroy after a good promote is only logged — the
/// edits are already home.
///
/// A failed snapshot is logged and the promote goes ahead, because a safety
/// net that blocks the deliverable would get switched off — unless the turn
/// had a reviewer release (`had_release`). Nobody approved that call, so its
/// effect never reaches the project without an undo: the track is kept.
pub(super) fn close_track(
    turn: &str,
    track: TurnTrack,
    undo: Option<&UndoStore>,
    had_release: bool,
    ledger: &mut crate::turn_ledger::TurnLedger,
) -> TrackClose {
    let name = track_dir_name(&track).unwrap_or_default();
    let path = track.path().display().to_string();
    let mut undoable = undo.is_some();
    if let Some(store) = undo {
        match track.diff_files() {
            Ok(files) => {
                if let Err(e) = store.snapshot(turn, track.project(), track.path(), &files) {
                    tracing::warn!(turn, error = %e, "undo snapshot failed");
                    undoable = false;
                }
            }
            Err(e) => {
                tracing::warn!(turn, error = %e, "undo snapshot skipped: diff failed");
                undoable = false;
            }
        }
    }
    if had_release && !undoable {
        tracing::error!(turn, track = %path, "a reviewer released a call and no undo could be saved; track kept");
        ledger.track_kept = Some(path.clone());
        super::track_reclaim::release(turn, &track);
        return finish(turn, &name, &path, TrackClose::KeptUndoUnavailable, 0);
    }
    let (outcome, files) = match track.promote() {
        Ok(out) => {
            let files = out.promoted;
            let count = files.len();
            ledger.files_changed = Some(
                files
                    .iter()
                    .map(|f| f.to_string_lossy().into_owned())
                    .collect(),
            );
            if !out.conflicts.is_empty() {
                // #2987: the project changed these too; its bytes were left
                // alone, so the track is the only copy of the turn's side.
                tracing::warn!(turn, track = %track.path().display(), conflicts = out.conflicts.len(), "promote conflict; track kept for review");
                ledger.promote_conflicts = out
                    .conflicts
                    .iter()
                    .map(|f| f.to_string_lossy().into_owned())
                    .collect();
                ledger.track_kept = Some(track.path().to_string_lossy().into_owned());
                super::track_reclaim::release(turn, &track);
                return finish(turn, &name, &path, TrackClose::Kept, count);
            }
            let turn_dirs = turn_target_dirs_of(&track);
            // Released first because `destroy` consumes the track: if it
            // then fails, the sweep can still take the leftover (#2152).
            super::track_reclaim::release(turn, &track);
            if let Err(e) = track.destroy() {
                tracing::warn!(turn, error = %e, "turn track promoted but not destroyed");
                (TrackClose::PromotedNotDestroyed, count)
            } else {
                for dir in turn_dirs {
                    remove_turn_target_in_background(turn, dir);
                }
                (TrackClose::Promoted, count)
            }
        }
        Err(e) => {
            tracing::error!(turn, track = %track.path().display(), error = %e, "promote failed; track kept for review");
            ledger.track_kept = Some(track.path().to_string_lossy().into_owned());
            super::track_reclaim::release(turn, &track);
            (TrackClose::Kept, 0)
        }
    };
    finish(turn, &name, &path, outcome, files)
}

/// One line per close, success included: a `turn track open` with no
/// matching close means the runtime died before closing (#1909).
fn finish(turn: &str, name: &str, path: &str, outcome: TrackClose, files: usize) -> TrackClose {
    tracing::info!(
        turn,
        track_name = name,
        track = path,
        outcome = outcome.as_str(),
        files,
        "turn track closed"
    );
    outcome
}

/// How a turn track was closed; `as_str` is the `outcome` log field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TrackClose {
    /// Promoted and the worktree removed.
    Promoted,
    /// Promoted, but the worktree is still on disk.
    PromotedNotDestroyed,
    /// Promote failed; the worktree is kept for review.
    Kept,
    /// The turn had a reviewer release and no undo snapshot; not promoted.
    KeptUndoUnavailable,
}

impl TrackClose {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Promoted => "promoted",
            Self::PromotedNotDestroyed => "promoted_not_destroyed",
            Self::Kept => "kept",
            Self::KeptUndoUnavailable => "kept_undo_unavailable",
        }
    }
}
