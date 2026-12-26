//! The reviewer half of `tool/hitl_respond` (reviewer spec §4.3, §7). The
//! runtime decides from its own state whether a verdict may release a call;
//! nothing the CLI says about the call or the mode is believed.

use std::path::PathBuf;
use std::sync::Arc;

use mur_common::hitl::reviewer::verdict::MAX_REASON_CHARS;
use mur_common::hitl::reviewer::{
    BlastRadius, Decision, ReviewerConfig, ReviewerMode, ReviewerVerdict, config, honoured,
};
use serde::Deserialize;
use serde_json::Value;

use super::ReviewerRelease;
use super::reviewer_registry::ReviewerRegistry;

/// `tool/hitl_respond` param carrying a [`Params`].
pub const VERDICT_PARAM: &str = "reviewer_verdict";

#[derive(Deserialize)]
struct Params {
    model_id: String,
    decision: Decision,
    matches_user_request: bool,
    blast_radius: BlastRadius,
    reason: String,
    latency_ms: u32,
}

/// `None` in the handler = this runtime accepts no reviewer release.
#[derive(Clone)]
pub struct ReviewerResponder {
    pub mur_home: PathBuf,
    pub agent: String,
    pub registry: Arc<ReviewerRegistry>,
}

impl ReviewerResponder {
    /// The release this answer asks for, or why it is refused. Refused before
    /// the registry entry is taken wherever possible, and always before the
    /// pending approval is, so the call stays with the human.
    pub fn release(&self, hitl_id: &str, params: &Value) -> Result<ReviewerRelease, String> {
        let p: Params = serde_json::from_value(params[VERDICT_PARAM].clone())
            .map_err(|e| format!("bad {VERDICT_PARAM}: {e}"))?;
        if !honoured(p.decision, p.matches_user_request, p.blast_radius) {
            return Err("the verdict does not allow this call".into());
        }
        let cfg = self.config().ok_or("the reviewer is not configured")?;
        let (mode, why) = config::mode_in_force(Some(&cfg), &self.mur_home);
        if mode != ReviewerMode::On {
            return Err(why.unwrap_or_else(|| "the reviewer is not on".into()));
        }
        if cfg.model.as_deref() != Some(p.model_id.as_str()) {
            return Err("the verdict is from another model".into());
        }
        let cap_bytes = cfg
            .checkpoint_cap_bytes
            .ok_or("hitl.reviewer.checkpoint_cap_bytes is not set")?;
        let (action_hash, call) = self
            .registry
            .take_eligible(hitl_id)
            .ok_or("not a reviewer-eligible call")?;
        let reason = mur_common::redact::redact_secrets(&p.reason);
        let reason = mur_common::redact::redact_credentials(&reason);
        Ok(ReviewerRelease {
            hitl_id: hitl_id.to_string(),
            action_hash,
            call,
            cap_bytes,
            verdict: ReviewerVerdict {
                model_id: p.model_id,
                decision: p.decision,
                reason: mur_common::redact::redact_home_path(&reason)
                    .chars()
                    .take(MAX_REASON_CHARS)
                    .collect(),
                blast_radius: p.blast_radius,
                snapshot_id: None,
                turn: None,
                latency_ms: p.latency_ms,
            },
        })
    }

    /// Read per release, so turning the reviewer off takes effect at once.
    fn config(&self) -> Option<ReviewerConfig> {
        let path = self
            .mur_home
            .join("agents")
            .join(&self.agent)
            .join("profile.yaml");
        let raw = std::fs::read_to_string(path).ok()?;
        let profile: mur_common::agent::AgentProfile = serde_yaml_ng::from_str(&raw).ok()?;
        let global =
            mur_common::config::Config::load_or_default(&self.mur_home.join("config.yaml"));
        config::resolved(&profile.hitl, &global)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hitl::batch::{EligibleCall, ReviewerTriage};
    use serde_json::json;

    fn minimal() -> mur_common::agent::AgentProfile {
        serde_yaml_ng::from_str(include_str!(
            "../../../mur-common/tests/fixtures/minimal_profile.yaml"
        ))
        .unwrap()
    }

    fn responder(home: &std::path::Path, mode: &str) -> ReviewerResponder {
        let dir = home.join("agents/qa");
        std::fs::create_dir_all(&dir).unwrap();
        let mut profile = minimal();
        profile.hitl.reviewer =
            Some(serde_yaml_ng::from_str(&format!("mode: {mode}\nmodel: m\n")).unwrap());
        std::fs::write(
            dir.join("profile.yaml"),
            serde_yaml_ng::to_string(&profile).unwrap(),
        )
        .unwrap();
        let registry = Arc::new(ReviewerRegistry::default());
        registry.insert(
            "h1",
            "hash",
            &ReviewerTriage::Eligible(EligibleCall {
                paths: vec!["/t/a".into()],
                bytes: Some(1),
                track_root: "/t".into(),
                cwd: "/t".into(),
            }),
        );
        ReviewerResponder {
            mur_home: home.to_path_buf(),
            agent: "qa".into(),
            registry,
        }
    }

    fn params(decision: &str) -> Value {
        json!({ VERDICT_PARAM: {
            "model_id": "m", "decision": decision, "matches_user_request": true,
            "blast_radius": "turn_track", "reason": "r", "latency_ms": 1,
        }})
    }

    /// `shadow`, and `on` without an eval record, release nothing whatever the
    /// CLI claims, and the refusal does not use up the registry entry.
    #[test]
    fn no_release_unless_the_runtime_itself_is_on() {
        let t = tempfile::tempdir().unwrap();
        for mode in ["off", "shadow", "on"] {
            let r = responder(t.path(), mode);
            assert!(r.release("h1", &params("allow")).is_err(), "{mode}");
            assert!(r.registry.take_eligible("h1").is_some(), "{mode}");
        }
    }

    #[test]
    fn an_ask_or_a_missing_verdict_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let r = responder(t.path(), "on");
        assert!(
            r.release("h1", &params("ask"))
                .unwrap_err()
                .contains("does not allow")
        );
        assert!(
            r.release("h1", &json!({}))
                .unwrap_err()
                .contains(VERDICT_PARAM)
        );
    }
}
