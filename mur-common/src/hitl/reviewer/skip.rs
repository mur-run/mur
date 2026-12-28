//! Shadow-skip records (spec `2026-12-05-hitl-shadow-skip-design`): the
//! in-scope gates the reviewer did not judge, each with one reason code.
//! Audit-only, like `HitlShadowVerdict`; nothing reads it to decide.

use serde::{Deserialize, Serialize};

use super::eligible::IneligibleReason;

/// A key of its own, not a verdict variant: an older `mur` warns on any
/// `hitl_shadow_verdict` note it cannot parse.
pub const SHADOW_SKIP_PAYLOAD_KEY: &str = "hitl_shadow_skip";

/// Why the CLI's shadow runner did not judge a call the runtime marked
/// eligible. Never accepted as an `IneligibleReason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    UntrustedOrigin,
    InputRedacted,
    NoModel,
    NoCwd,
    /// The runtime sent no usable turn-track root with an eligible call
    /// (reviewer PR-2 plan, Task 2): absent, relative, or failing a check.
    NoTrackRoot,
    ModelUnavailable,
    ModelTimeout,
    ModelError,
    OffSchema,
    /// The circuit breaker is tripped, so the model was not called (§8).
    BreakerTripped,
    /// The reply hit the output token limit, so there is no whole verdict.
    /// Older builds recorded this as `off_schema`.
    ReplyTruncated,
}

impl SkipReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::UntrustedOrigin => "untrusted_origin",
            Self::InputRedacted => "input_redacted",
            Self::NoModel => "no_model",
            Self::NoCwd => "no_cwd",
            Self::NoTrackRoot => "no_track_root",
            Self::ModelUnavailable => "model_unavailable",
            Self::ModelTimeout => "model_timeout",
            Self::ModelError => "model_error",
            Self::OffSchema => "off_schema",
            Self::BreakerTripped => "breaker_tripped",
            Self::ReplyTruncated => "reply_truncated",
        }
    }
}

/// Which side decided the gate was not judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", content = "reason", rename_all = "snake_case")]
pub enum ShadowOutcome {
    NotEligible(IneligibleReason),
    Skipped(SkipReason),
}

impl ShadowOutcome {
    pub fn stage(&self) -> &'static str {
        match self {
            Self::NotEligible(_) => "not_eligible",
            Self::Skipped(_) => "skipped",
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::NotEligible(r) => r.code(),
            Self::Skipped(r) => r.code(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HitlShadowSkip {
    pub hitl_id: String,
    /// From the runtime's registry, never from the CLI.
    pub action_hash: String,
    #[serde(flatten)]
    pub outcome: ShadowOutcome,
    /// What, within `reason`, stopped the gate: today only for
    /// `unparsed_command`, e.g. `segment_head:cd` (parent spec rev 4, §14).
    /// From the registry, never from the CLI. Optional and additive: a note
    /// without it, or an older `mur` reading one with it, parses unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl HitlShadowSkip {
    pub fn to_payload(&self) -> serde_json::Value {
        serde_json::json!({ SHADOW_SKIP_PAYLOAD_KEY: self })
    }

    pub fn from_payload(p: &serde_json::Value) -> Option<Self> {
        serde_json::from_value(p.get(SHADOW_SKIP_PAYLOAD_KEY)?.clone()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hitl::reviewer::HitlShadowVerdict;

    fn skip(outcome: ShadowOutcome) -> HitlShadowSkip {
        HitlShadowSkip {
            hitl_id: "h".into(),
            action_hash: "a".into(),
            outcome,
            detail: None,
        }
    }

    #[test]
    fn round_trips_with_a_flat_stage_and_reason() {
        let s = skip(ShadowOutcome::NotEligible(
            IneligibleReason::UnparsedCommand,
        ));
        let p = s.to_payload();
        assert_eq!(p[SHADOW_SKIP_PAYLOAD_KEY]["stage"], "not_eligible");
        assert_eq!(p[SHADOW_SKIP_PAYLOAD_KEY]["reason"], "unparsed_command");
        assert_eq!(HitlShadowSkip::from_payload(&p), Some(s));
        let s = skip(ShadowOutcome::Skipped(SkipReason::ModelTimeout));
        assert_eq!(HitlShadowSkip::from_payload(&s.to_payload()), Some(s));
    }

    #[test]
    fn detail_is_optional_both_ways() {
        let mut s = skip(ShadowOutcome::NotEligible(
            IneligibleReason::UnparsedCommand,
        ));
        assert!(
            s.to_payload()[SHADOW_SKIP_PAYLOAD_KEY]
                .get("detail")
                .is_none()
        );
        s.detail = Some("segment_head:cd".into());
        let p = s.to_payload();
        assert_eq!(p[SHADOW_SKIP_PAYLOAD_KEY]["detail"], "segment_head:cd");
        assert_eq!(HitlShadowSkip::from_payload(&p), Some(s));
    }

    /// A note written before `detail` existed, as stored bytes: it must
    /// still parse, with no detail, and re-serialize without the key.
    #[test]
    fn a_legacy_note_without_detail_parses() {
        let raw = r#"{"hitl_shadow_skip":{"hitl_id":"h","action_hash":"a","stage":"not_eligible","reason":"unparsed_command"}}"#;
        let p: serde_json::Value = serde_json::from_str(raw).unwrap();
        let s = HitlShadowSkip::from_payload(&p).expect("legacy note parses");
        assert_eq!(
            s,
            skip(ShadowOutcome::NotEligible(
                IneligibleReason::UnparsedCommand
            ))
        );
        assert_eq!(s.to_payload(), p, "no detail key is added on rewrite");
        let raw = r#"{"hitl_shadow_skip":{"hitl_id":"h","action_hash":"a","stage":"skipped","reason":"model_timeout"}}"#;
        let p: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert_eq!(
            HitlShadowSkip::from_payload(&p).and_then(|s| s.detail),
            None
        );
    }

    /// A note with `detail`, as the new runtime stores it: fixed bytes, so a
    /// renamed field or key breaks this test rather than old readers.
    #[test]
    fn a_note_with_detail_has_a_stable_shape() {
        let raw = r#"{"hitl_shadow_skip":{"hitl_id":"h","action_hash":"a","stage":"not_eligible","reason":"unparsed_command","detail":"segment_head:cd"}}"#;
        let p: serde_json::Value = serde_json::from_str(raw).unwrap();
        let mut want = skip(ShadowOutcome::NotEligible(
            IneligibleReason::UnparsedCommand,
        ));
        want.detail = Some("segment_head:cd".into());
        assert_eq!(HitlShadowSkip::from_payload(&p), Some(want.clone()));
        assert_eq!(want.to_payload(), p);
    }

    #[test]
    fn a_skip_is_not_a_verdict_nor_a_revocation() {
        let p = skip(ShadowOutcome::Skipped(SkipReason::UntrustedOrigin)).to_payload();
        assert!(HitlShadowVerdict::from_payload(&p).is_none());
        assert!(crate::hitl::HitlRevocation::from_payload(&p).is_none());
    }

    #[test]
    fn a_cli_reason_is_not_a_runtime_reason() {
        let p = serde_json::json!({ SHADOW_SKIP_PAYLOAD_KEY: {
            "hitl_id": "h", "action_hash": "a", "stage": "not_eligible", "reason": "model_timeout"
        }});
        assert!(HitlShadowSkip::from_payload(&p).is_none());
    }

    #[test]
    fn codes_match_serde() {
        for r in [
            SkipReason::UntrustedOrigin,
            SkipReason::OffSchema,
            SkipReason::BreakerTripped,
            SkipReason::ReplyTruncated,
            SkipReason::NoCwd,
            SkipReason::NoTrackRoot,
        ] {
            assert_eq!(serde_json::to_value(r).unwrap(), r.code());
        }
        for r in [
            IneligibleReason::HookAsked,
            IneligibleReason::CacheDir,
            IneligibleReason::TrackUnresolvable,
        ] {
            assert_eq!(serde_json::to_value(r).unwrap(), r.code());
        }
    }
}
