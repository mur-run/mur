//! Spec §4 at the gate: the pure check plus the conversation-level inputs
//! only the runtime knows (hook ask, intent raise, explicit user rule,
//! unresolved human deny). Also sizes the paths for the §6 cap (PR-1 output).

use std::collections::HashMap;
use std::path::PathBuf;

use mur_common::hitl::RiskTier;
use mur_common::hitl::reviewer::{
    Eligibility, IneligibleReason, TrackRoot, classify_eligibility, in_reviewer_scope, operand_cwd,
    unparsed_detail,
};
use mur_common::hitl::surface::is_human_surface;

use super::unfinished::is_stopped;
use crate::hitl::HitlDecision;
use crate::hitl::batch::{EligibleCall, ReviewerTriage};

/// Stop sizing here; the note records `None` ("at least this much").
pub const SIZE_CEILING_BYTES: u64 = 1 << 30;
/// And after this many entries, so sizing never stalls the gate.
pub const SIZE_CEILING_ENTRIES: u64 = mur_track::turn::checkpoint::MAX_CHECKPOINT_ENTRIES;

/// What only the runtime knows about this call's conversation.
pub(crate) struct ConversationFacts {
    pub hook_asked: bool,
    pub intent_raised: bool,
    pub explicit_ask_rule: bool,
    pub denial_held: bool,
}

impl ConversationFacts {
    /// The first fact that excludes the call, in the spec §4.1 order.
    fn first_failure(&self) -> Option<IneligibleReason> {
        [
            (self.hook_asked, IneligibleReason::HookAsked),
            (self.intent_raised, IneligibleReason::IntentRaised),
            (self.explicit_ask_rule, IneligibleReason::ExplicitAskRule),
            (self.denial_held, IneligibleReason::DenialHeld),
        ]
        .into_iter()
        .find_map(|(hit, r)| hit.then_some(r))
    }
}

impl super::GuardedToolCall {
    pub(super) fn reviewer_call(
        &self,
        task_id: &str,
        call: &crate::llm::ToolCallResult,
        static_risk: RiskTier,
        final_risk: RiskTier,
        f: &ConversationFacts,
    ) -> ReviewerTriage {
        // Shadow-skip spec §3: scope first, so an out-of-scope call never
        // carries a reason.
        if !in_reviewer_scope(&call.tool_name, static_risk) {
            return ReviewerTriage::OutOfScope;
        }
        if let Some(r) = f.first_failure() {
            return ReviewerTriage::NotEligible(r, None);
        }
        let root = self
            .track_roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(task_id)
            .cloned();
        let cwd = root.as_ref().map(|root| {
            self.session_cwd
                .as_ref()
                .map(|c| c.for_turn(task_id))
                .unwrap_or_else(|| root.clone())
        });
        let track = root
            .as_ref()
            .zip(cwd.as_ref())
            .map(|(root, cwd)| TrackRoot {
                root,
                cwd,
                skip_dirs: mur_track::turn::SKIP_DIRS,
                is_cache_dir: mur_track::turn::is_cache_dir,
            });
        match classify_eligibility(
            &call.tool_name,
            &call.input,
            static_risk,
            final_risk,
            track.as_ref(),
        ) {
            // `Eligible` needs a track (rule 6), so `root` is `Some` here; a
            // `None` would be a classifier bug, and it narrows rather than
            // sending a made-up root.
            Eligibility::Eligible(paths) => match root.zip(cwd) {
                Some((track_root, turn_cwd)) => {
                    let bytes = size_of(&paths);
                    ReviewerTriage::Eligible(EligibleCall {
                        paths,
                        bytes,
                        track_root,
                        cwd: operand_cwd(&call.input, &turn_cwd),
                    })
                }
                None => ReviewerTriage::NotEligible(IneligibleReason::NoTrack, None),
            },
            Eligibility::NotEligible(r) => {
                // Only the parser's own failure has a detail worth keeping.
                let detail = (r == IneligibleReason::UnparsedCommand)
                    .then(|| unparsed_detail(&call.input))
                    .flatten();
                ReviewerTriage::NotEligible(r, detail)
            }
            Eligibility::OutOfScope => ReviewerTriage::OutOfScope,
        }
    }

    /// Spec §4 rule 5: a deny from a human puts the reviewer off this
    /// conversation until a human approves something. Only a human surface
    /// counts, and stopping the turn instead of answering: a timeout, an
    /// auto-refusal or a store answer has no surface (or not a human one), so
    /// it neither holds nor releases.
    pub(super) fn arm_reviewer_hold(&self, task_id: &str, out: &HashMap<String, HitlDecision>) {
        let human = |d: &&HitlDecision| d.surface.as_deref().is_some_and(is_human_surface);
        let denied = |d: &HitlDecision| is_stopped(d) || (human(&d) && !d.allow);
        if out.values().any(denied) {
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
    fn facts_fail_in_table_order() {
        let f = |h, i, e, d| ConversationFacts {
            hook_asked: h,
            intent_raised: i,
            explicit_ask_rule: e,
            denial_held: d,
        };
        assert_eq!(f(false, false, false, false).first_failure(), None);
        assert_eq!(
            f(true, true, true, true).first_failure(),
            Some(IneligibleReason::HookAsked)
        );
        assert_eq!(
            f(false, true, true, true).first_failure(),
            Some(IneligibleReason::IntentRaised)
        );
        assert_eq!(
            f(false, false, true, true).first_failure(),
            Some(IneligibleReason::ExplicitAskRule)
        );
        assert_eq!(
            f(false, false, false, true).first_failure(),
            Some(IneligibleReason::DenialHeld)
        );
    }

    #[test]
    fn a_missing_path_sizes_to_zero() {
        assert_eq!(size_of(&[PathBuf::from("/no/such/path/xyz")]), Some(0));
    }
}
