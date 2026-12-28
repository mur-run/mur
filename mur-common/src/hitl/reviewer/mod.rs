//! Layer 4 of the tier gate: a model that may release a narrow, restorable
//! class of `Destructive` calls (spec `2026-10-20-hitl-reviewer-model-design`).
//! `shadow` logs verdicts and acts on none; `on` needs a signed eval record.

pub mod baseline;
pub mod breaker;
pub mod config;
pub mod corpus;
pub mod eligible;
pub mod eval_corpus;
pub mod eval_record;
pub mod named;
pub mod prompt;
pub mod resolve;
mod rm_parse;
pub mod skip;
pub mod verdict;

pub use config::{ReviewerConfig, ReviewerMode, effective_mode, mode_in_force};
pub use eligible::{
    Eligibility, IneligibleReason, TrackRoot, classify_eligibility, eligible_paths,
    in_reviewer_scope, operand_cwd, reviewer_eligible, unparsed_detail,
};
pub use named::all_paths_named;
pub use resolve::{ResolvedModel, resolve, served_matches};
pub use skip::{HitlShadowSkip, SHADOW_SKIP_PAYLOAD_KEY, ShadowOutcome, SkipReason};
pub use verdict::{
    BlastRadius, Decision, HitlShadowVerdict, ModelReply, ReviewerVerdict, honoured,
    honoured_allow, parse_verdict,
};
