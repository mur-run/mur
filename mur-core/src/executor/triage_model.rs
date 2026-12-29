//! The model half of pre-dispatch triage: the `ask` closure that
//! [`super::triage::triage`] takes, backed by the registry entry named by
//! `roles.triage`.
//!
//! This module owns transport only. It does NOT decide anything: it returns
//! the model's raw reply, and `triage::parse_verdict` / `triage::decide` are
//! what bind it. Keeping the split means a compromised or confused model can
//! at worst produce a verdict that `decide` overrides, never a decision.
//!
//! Every failure is an `Err(String)` carrying why, because the caller's
//! contract is to degrade to `Proceed` with that string recorded — a triage
//! model that can panic or hang is a new way to take the fleet down.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use mur_agent_runtime::llm::local_media::{Ask, LocalMediaModel};
use mur_common::model::{ModelEntry, ModelRegistry, TRIAGE_ROLE};

use super::triage::TRIAGE_SYSTEM;
use crate::conversations::backend::{ChatBackend, ChatRequest};

/// Telemetry stage name for triage calls.
const TRIAGE_STAGE: &str = "fleet_triage";
const TRIAGE_MAX_TOKENS: u32 = 512;
/// A verdict that changes between identical runs is not a verdict.
const TRIAGE_TEMPERATURE: f32 = 0.0;

pub enum TriageModel {
    /// The entry the user chose.
    Registry {
        backend: Arc<dyn ChatBackend>,
        model: String,
    },
    /// The Hub's built-in model, while none is chosen.
    Bundled(LocalMediaModel),
}

impl TriageModel {
    /// `Err` when no model is set or it cannot be used — the caller degrades,
    /// it does not block dispatch.
    pub fn from_home(home: &Path) -> Result<Self, String> {
        let registry = ModelRegistry::load_from(&home.join("models.yaml"))
            .map_err(|e| format!("models.yaml cannot be read: {e}"))?;
        let Some(role) = registry.roles.get(TRIAGE_ROLE) else {
            return LocalMediaModel::bundled(home)
                .map(Self::Bundled)
                .map_err(|_| {
                    "no model is set for triage; set one with \
                     `mur model role set triage <model>`"
                        .to_string()
                });
        };
        let id = registry.resolve_role(TRIAGE_ROLE).ok_or_else(|| {
            format!(
                "triage model `{}` is no longer in the model registry",
                role.primary
            )
        })?;
        Self::from_entry(&registry.models[id]).map_err(|e| format!("{e:#}"))
    }

    /// Reads the entry's key, so it can block for as long as that takes.
    /// The error is an [`UnsupportedProvider`] when triage can never use it.
    ///
    /// [`UnsupportedProvider`]: crate::conversations::backend::factory::UnsupportedProvider
    pub fn from_entry(entry: &ModelEntry) -> anyhow::Result<Self> {
        // One backend for exactly this entry: no fallback chain is consulted.
        let cfg = crate::skill_llm::backend_config_from_entry(entry);
        let backend = crate::conversations::backend::factory::build_for_stage(&cfg, TRIAGE_STAGE)
            .with_context(|| format!("triage model `{}`", entry.model))?;
        Ok(Self::Registry {
            backend,
            model: entry.model.clone(),
        })
    }

    /// Ask the model. Returns its raw text reply; parsing is not this
    /// module's job.
    ///
    /// `timeout` is enforced on the whole request, not just connect: the
    /// point of triage is to cost less than the run it might prevent, so a
    /// model that stalls must lose, not hold the dispatcher.
    pub async fn ask(&self, prompt: String, timeout: Duration) -> Result<String, String> {
        let (backend, model) = match self {
            Self::Bundled(model) => {
                return model
                    .ask(Ask {
                        system: Some(TRIAGE_SYSTEM),
                        text: &prompt,
                        png: None,
                        max_tokens: TRIAGE_MAX_TOKENS,
                        temperature: Some(TRIAGE_TEMPERATURE),
                        timeout,
                    })
                    .await
                    .map_err(|e| e.to_string());
            }
            Self::Registry { backend, model } => (backend, model),
        };
        let request = backend.generate(ChatRequest {
            model,
            system: Some(TRIAGE_SYSTEM),
            user: &prompt,
            max_tokens: TRIAGE_MAX_TOKENS,
            temperature: Some(TRIAGE_TEMPERATURE),
            stop: vec![],
            cache_system: false,
            cache_user_prefix: None,
        });
        let reply = tokio::time::timeout(timeout, request)
            .await
            .map_err(|_| format!("`{model}` did not answer within {timeout:?}"))?
            .map_err(|e| format!("`{model}` failed: {e:#}"))?;
        // An empty verdict would surface as "unparseable" and hide the fact
        // that the model never said anything.
        if reply.text.trim().is_empty() {
            return Err(format!(
                "`{model}` returned no text (thinking may have used up its output limit)"
            ));
        }
        Ok(reply.text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::triage::{Basis, Decision, triage};
    use mur_common::limits::{Resolved, ResolvedLimits, Source, Stuck};
    use mur_common::model::{BillingMode, RoleEntry};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const GOOD_VERDICT: &str = r#"{"complexity":"XL","ambiguity":4,"dependency_risk":3,
        "recommended_action":"split","proposed_splits":["extract the gate","wire the ceiling"],
        "confidence":0.9,"reasons":["touches two crates"]}"#;

    fn limits() -> ResolvedLimits {
        ResolvedLimits {
            deadline: Resolved {
                value: Some(Duration::from_secs(1800)),
                source: Source::BuiltIn,
            },
            stuck: Resolved {
                value: Stuck::After(Duration::from_secs(600)),
                source: Source::BuiltIn,
            },
            cost_usd: Resolved {
                value: Some(5.0),
                source: Source::BuiltIn,
            },
        }
    }

    fn entry(base_url: &str) -> ModelEntry {
        ModelEntry {
            provider: "openai".into(),
            model: "some-model".into(),
            base_url: Some(base_url.into()),
            billing: Some(BillingMode::Local),
            ..Default::default()
        }
    }

    async fn server(status: u16, body: serde_json::Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        server
    }

    fn completion(content: &str) -> serde_json::Value {
        serde_json::json!({
            "choices": [ { "message": { "role": "assistant", "content": content } } ]
        })
    }

    /// A home whose `roles.triage` names `primary`, with `entry` as `m`.
    fn home(primary: &str, entry: ModelEntry) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let mut reg = ModelRegistry::default();
        reg.models.insert("m".into(), entry);
        reg.roles.insert(
            TRIAGE_ROLE.into(),
            RoleEntry {
                primary: primary.into(),
                ..Default::default()
            },
        );
        reg.save_to(&tmp.path().join("models.yaml")).unwrap();
        tmp
    }

    #[tokio::test]
    async fn the_role_names_the_model_that_decides() {
        let server = server(200, completion(GOOD_VERDICT)).await;
        let home = home("m", entry(&format!("{}/v1", server.uri())));
        let model = TriageModel::from_home(home.path()).unwrap();
        let l = limits();
        let outcome = triage(
            "refactor the tier ceiling across mur-core and mur-agent-runtime",
            &l,
            Duration::from_secs(5),
            |p| async move { model.ask(p, Duration::from_secs(5)).await },
        )
        .await;
        assert_eq!(outcome.decision, Decision::Split);
        assert!(
            matches!(outcome.basis, Basis::Verdict(_)),
            "{:?}",
            outcome.basis
        );
        assert_eq!(outcome.limits, l, "triage must never widen the budget");

        let sent = &server.received_requests().await.unwrap()[0];
        let body: serde_json::Value = sent.body_json().unwrap();
        assert_eq!(body["model"], "some-model");
        assert_eq!(body["temperature"], 0.0);
        assert_eq!(
            body["messages"][0]["content"], TRIAGE_SYSTEM,
            "the system prompt must be the one that forbids turn estimates"
        );
        let task = body["messages"][1]["content"].as_str().unwrap();
        assert!(task.contains("refactor the tier ceiling"), "{task}");
    }

    #[tokio::test]
    async fn an_empty_reply_is_an_error_not_an_empty_verdict() {
        let server = server(200, completion("   ")).await;
        let model = TriageModel::from_entry(&entry(&format!("{}/v1", server.uri()))).unwrap();
        let e = model.ask("t".into(), Duration::from_secs(5)).await;
        assert!(e.as_ref().is_err_and(|e| e.contains("no text")), "{e:?}");
    }

    #[tokio::test]
    async fn a_refusal_carries_the_servers_reason() {
        let server = server(400, serde_json::json!({ "error": "model not loaded" })).await;
        let model = TriageModel::from_entry(&entry(&format!("{}/v1", server.uri()))).unwrap();
        let e = model
            .ask("t".into(), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(e.contains("400") && e.contains("model not loaded"), "{e}");
    }

    #[tokio::test]
    async fn a_dead_model_never_blocks_dispatch() {
        // Port 1 is reserved and nothing listens there.
        let model = TriageModel::from_entry(&entry("http://127.0.0.1:1/v1")).unwrap();
        let outcome = triage(
            "refactor the executor",
            &limits(),
            Duration::from_secs(3),
            |p| async move { model.ask(p, Duration::from_secs(2)).await },
        )
        .await;
        assert_eq!(outcome.decision, Decision::Proceed);
        assert!(
            matches!(outcome.basis, Basis::Degraded(_)),
            "{:?}",
            outcome.basis
        );
    }

    #[test]
    fn without_a_role_or_the_hub_the_reason_says_how_to_set_one() {
        let tmp = tempfile::tempdir().unwrap();
        let e = TriageModel::from_home(tmp.path()).err().unwrap();
        assert!(e.contains("mur model role set triage"), "{e}");
    }

    #[test]
    fn a_role_whose_model_was_removed_names_it() {
        let home = home("gone", entry("http://127.0.0.1:1/v1"));
        let e = TriageModel::from_home(home.path()).err().unwrap();
        assert!(e.contains("gone"), "{e}");
    }
}
