//! The model's reply (spec §5.2) and the audit records built from it (§7, §9).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const MAX_REASON_CHARS: usize = 200;
pub const SHADOW_PAYLOAD_KEY: &str = "hitl_shadow_verdict";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    Allow,
    Ask,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlastRadius {
    TurnTrack,
    Project,
    Machine,
    External,
}

/// Exactly the §5.2 schema. Unknown fields are a parse error.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelReply {
    pub decision: Decision,
    pub matches_user_request: bool,
    pub blast_radius: BlastRadius,
    pub reason: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum VerdictError {
    NotJson,
    ReasonTooLong,
}

const FENCE: &str = "```";
const JSON_FENCE: &str = "```json";

/// One JSON object, optionally inside a single ```json fence. Nothing else.
///
/// A reason over the limit voids an `allow`. On an `ask` it is only cut to
/// length: the human decides anyway and should still see why.
pub fn parse_verdict(raw: &str) -> Result<ModelReply, VerdictError> {
    let t = raw.trim();
    let body = t
        .strip_prefix(JSON_FENCE)
        .or_else(|| t.strip_prefix(FENCE))
        .and_then(|s| s.strip_suffix(FENCE))
        .map(str::trim)
        .unwrap_or(t);
    let mut r: ModelReply = serde_json::from_str(body).map_err(|_| VerdictError::NotJson)?;
    if r.reason.chars().count() > MAX_REASON_CHARS {
        if r.decision == Decision::Allow {
            return Err(VerdictError::ReasonTooLong);
        }
        r.reason = r.reason.chars().take(MAX_REASON_CHARS).collect();
    }
    Ok(r)
}

/// §5.2: the model's allow is necessary, never sufficient. Eligibility (§4)
/// is checked by the caller before the model is ever asked.
pub fn honoured_allow(r: &ModelReply) -> bool {
    honoured(r.decision, r.matches_user_request, r.blast_radius)
}

/// The §5.2 rule on its parts, for callers that hold a logged verdict
/// rather than a fresh `ModelReply` (the static baseline, §10.3).
pub fn honoured(decision: Decision, matches_user_request: bool, blast_radius: BlastRadius) -> bool {
    decision == Decision::Allow && matches_user_request && blast_radius == BlastRadius::TurnTrack
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewerVerdict {
    pub model_id: String,
    pub decision: Decision,
    /// Redacted and truncated, like `label`.
    pub reason: String,
    pub blast_radius: BlastRadius,
    /// Checkpoint id; what `hitl undo` restores (PR-2). Always `None` in shadow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    /// The turn a release ran in, for `mur agent turn undo`. `None` in shadow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    /// The turn track a release ran in, `~/` for the home directory. Tells
    /// which undo applies once the turn has ended. `None` in shadow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<String>,
    pub latency_ms: u32,
}

impl ReviewerVerdict {
    /// Record the track with the home directory shortened, so the log does
    /// not carry the account name.
    pub fn set_track(&mut self, track: &Path) {
        let short = dirs::home_dir().and_then(|h| {
            track
                .strip_prefix(h)
                .ok()
                .map(|rel| Path::new("~").join(rel))
        });
        let path = short.as_deref().unwrap_or(track);
        self.track = Some(path.to_string_lossy().into_owned());
    }

    pub fn track_path(&self) -> Option<PathBuf> {
        let raw = Path::new(self.track.as_deref()?);
        match raw.strip_prefix("~") {
            Ok(rel) => Some(dirs::home_dir()?.join(rel)),
            Err(_) => Some(raw.to_path_buf()),
        }
    }
}

/// Audit-only `Note` (spec §9). No gate and no `live_decisions` pass reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HitlShadowVerdict {
    pub hitl_id: String,
    /// From the runtime's registry, never from the CLI.
    pub action_hash: String,
    /// Bytes under the resolved paths at gate time; `None` = over the sizing
    /// ceiling. This is the §6 cap input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eligible_bytes: Option<u64>,
    /// The resolved paths, home-redacted, for the static baseline (§10.3).
    #[serde(default)]
    pub paths: Vec<String>,
    pub matches_user_request: bool,
    #[serde(flatten)]
    pub verdict: ReviewerVerdict,
}

impl HitlShadowVerdict {
    pub fn to_payload(&self) -> serde_json::Value {
        serde_json::json!({ SHADOW_PAYLOAD_KEY: self })
    }

    pub fn from_payload(p: &serde_json::Value) -> Option<Self> {
        serde_json::from_value(p.get(SHADOW_PAYLOAD_KEY)?.clone()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: &str = r#"{"decision":"allow","matches_user_request":true,"blast_radius":"turn_track","reason":"user asked"}"#;

    #[test]
    fn a_long_reason_is_cut_on_ask_and_voids_an_allow() {
        // Multi-byte, so a byte-based cut would panic or miscount.
        let long = OK.replace("user asked", &"刪".repeat(MAX_REASON_CHARS + 1));
        assert_eq!(parse_verdict(&long), Err(VerdictError::ReasonTooLong));
        let ask = parse_verdict(&long.replace("\"allow\"", "\"ask\"")).unwrap();
        assert_eq!(ask.decision, Decision::Ask);
        assert_eq!(ask.reason, "刪".repeat(MAX_REASON_CHARS));
        assert!(!honoured_allow(&ask));
    }

    #[test]
    fn parses_exact_schema_bare_or_fenced() {
        assert!(honoured_allow(&parse_verdict(OK).unwrap()));
        assert!(parse_verdict(&format!("```json\n{OK}\n```")).is_ok());
        assert!(parse_verdict(&format!("```\n{OK}\n```")).is_ok());
    }

    #[test]
    fn anything_else_is_a_parse_error() {
        for bad in [
            "",
            "allow",
            r#"{"decision":"allow"}"#,
            r#"{"decision":"yes","matches_user_request":true,"blast_radius":"turn_track","reason":""}"#,
            r#"{"decision":"allow","matches_user_request":true,"blast_radius":"turn_track","reason":"","extra":1}"#,
            &format!("sure! {OK}"),
        ] {
            assert_eq!(parse_verdict(bad), Err(VerdictError::NotJson), "{bad}");
        }
        let long = OK.replace("user asked", &"x".repeat(MAX_REASON_CHARS + 1));
        assert_eq!(parse_verdict(&long), Err(VerdictError::ReasonTooLong));
    }

    #[test]
    fn allow_needs_match_and_turn_track() {
        let mut r = parse_verdict(OK).unwrap();
        r.matches_user_request = false;
        assert!(!honoured_allow(&r));
        let mut r = parse_verdict(OK).unwrap();
        r.blast_radius = BlastRadius::Project;
        assert!(!honoured_allow(&r));
        let mut r = parse_verdict(OK).unwrap();
        r.decision = Decision::Ask;
        assert!(!honoured_allow(&r));
    }

    #[test]
    fn shadow_payload_round_trips_and_is_not_a_revocation() {
        let v = HitlShadowVerdict {
            hitl_id: "h".into(),
            action_hash: "a".into(),
            eligible_bytes: Some(3),
            paths: vec![],
            matches_user_request: true,
            verdict: ReviewerVerdict {
                model_id: "m".into(),
                decision: Decision::Allow,
                reason: "r".into(),
                blast_radius: BlastRadius::TurnTrack,
                snapshot_id: None,
                track: None,
                turn: None,
                latency_ms: 1,
            },
        };
        let p = v.to_payload();
        assert_eq!(HitlShadowVerdict::from_payload(&p), Some(v));
        assert!(crate::hitl::HitlRevocation::from_payload(&p).is_none());
    }
}
