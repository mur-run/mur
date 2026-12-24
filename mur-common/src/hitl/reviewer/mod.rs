//! Layer 4 of the tier gate: a model that may release a narrow, restorable
//! class of `Destructive` calls (spec `2026-10-20-hitl-reviewer-model-design`).
//! PR-1 is shadow only: every verdict is logged and none is acted on.

pub mod baseline;
pub mod config;
pub mod corpus;
pub mod eligible;
pub mod prompt;
mod rm_parse;
pub mod skip;
pub mod verdict;

pub use config::{ReviewerConfig, ReviewerMode, effective_mode};
pub use eligible::{
    Eligibility, IneligibleReason, TrackRoot, classify_eligibility, eligible_paths,
    in_reviewer_scope, operand_cwd, reviewer_eligible, unparsed_detail,
};
pub use skip::{HitlShadowSkip, SHADOW_SKIP_PAYLOAD_KEY, ShadowOutcome, SkipReason};
pub use verdict::{
    BlastRadius, Decision, HitlShadowVerdict, ModelReply, ReviewerVerdict, honoured,
    honoured_allow, parse_verdict,
};
