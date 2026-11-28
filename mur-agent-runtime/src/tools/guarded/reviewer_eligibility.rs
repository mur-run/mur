//! Spec §4 at the gate: the pure check plus the conversation-level inputs
//! only the runtime knows (hook ask, intent raise, explicit user rule,
//! unresolved human deny). Also sizes the paths for the §6 cap (PR-1 output).

use std::collections::HashMap;
use std::path::PathBuf;

use mur_common::hitl::RiskTier;
use mur_common::hitl::reviewer::{TrackRoot, eligible_paths};
use mur_common::hitl::surface::is_human_surface;

use crate::hitl::HitlDecision;
use crate::hitl::batch::EligibleCall;

/// Stop sizing here; the note records `None` ("at least this much").
pub const SIZE_CEILING_BYTES: u64 = 1 << 30;
/// And after this many entries, so sizing never stalls the gate.
pub const SIZE_CEILING_ENTRIES: u64 = 200_000;

/// What only the runtime knows about this call's conversation.
pub(crate) struct ConversationFacts {
    pub hook_asked: bool,
    pub intent_raised: bool,
    pub explicit_ask_rule: bool,
    pub denial_held: bool,
}

impl super::GuardedToolCall {
    pub(super) fn reviewer_call(
        &self,
        task_id: &str,
        call: &crate::llm::ToolCallResult,
        static_risk: RiskTier,
        final_risk: RiskTier,
        f: &ConversationFacts,
    ) -> Option<EligibleCall> {
        if f.hook_asked || f.intent_raised || f.explicit_ask_rule || f.denial_held {
            return None;
        }
        let root = self
            .track_roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(task_id)
            .cloned()?;
        let cwd = self
            .session_cwd
            .as_ref()
            .map(|c| c.for_turn(task_id))
            .unwrap_or_else(|| root.clone());
        let track = TrackRoot {
            root: &root,
            cwd: &cwd,
            skip_dirs: mur_track::turn::SKIP_DIRS,
            is_cache_dir: mur_track::turn::is_cache_dir,
        };
        let paths = eligible_paths(
            &call.tool_name,
            &call.input,
            static_risk,
            final_risk,
            Some(&track),
        )?;
        let bytes = size_of(&paths);
        Some(EligibleCall { paths, bytes })
    }

    /// Spec §4 rule 5: a deny from a human puts the reviewer off this
    /// conversation until a human approves something. Only a human surface
    /// counts: a timeout, an auto-refusal or a store answer has no surface
    /// (or not a human one), so it neither holds nor releases.
    pub(super) fn arm_reviewer_hold(&self, task_id: &str, out: &HashMap<String, HitlDecision>) {
        let human = |d: &&HitlDecision| d.surface.as_deref().is_some_and(is_human_surface);
        if out.values().filter(human).any(|d| !d.allow) {
            self.denial_ledger.hold_reviewer(task_id);
        } else if out.values().filter(human).any(|d| d.allow) {
            self.denial_ledger.release_reviewer(task_id);
        }
    }
}

/// Total file bytes under `paths`; `None` past a ceiling. A symlink adds
/// nothing: `rm` removes the link, not what it points at, so neither its
/// target nor the link's own few bytes are at stake.
pub(crate) fn size_of(paths: &[PathBuf]) -> Option<u64> {
    let (mut bytes, mut entries) = (0u64, 0u64);
    let mut stack: Vec<PathBuf> = paths.to_vec();
    while let Some(p) = stack.pop() {
        entries += 1;
        if entries > SIZE_CEILING_ENTRIES || bytes > SIZE_CEILING_BYTES {
            return None;
        }
        let Ok(m) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if m.file_type().is_symlink() {
            continue;
        }
        if m.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&p) {
                stack.extend(rd.flatten().map(|e| e.path()));
            }
        } else {
            bytes += m.len();
        }
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_files_and_directories_without_following_links() {
        let td = tempfile::tempdir().unwrap();
        let d = td.path().join("d");
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("a"), [0u8; 10]).unwrap();
        std::fs::write(d.join("sub/b"), [0u8; 5]).unwrap();
        assert_eq!(size_of(std::slice::from_ref(&d)), Some(15));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(td.path(), d.join("loop")).unwrap();
            assert_eq!(size_of(&[d]), Some(15), "a symlink is not followed");
        }
    }

    #[test]
    fn a_missing_path_sizes_to_zero() {
        assert_eq!(size_of(&[PathBuf::from("/no/such/path/xyz")]), Some(0));
    }
}
