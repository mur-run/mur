//! The reviewer model call (spec §5.2): one fresh, tool-less request per
//! gate, bounded by a timeout, and parsed against the exact verdict schema.
//! Every failure is a [`ReviewFailure`]; the human decides either way, and
//! the shadow runner records the failure as a skip.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use mur_common::hitl::reviewer::named::UNNAMED_PATH_REASON;
use mur_common::hitl::reviewer::prompt::{REVIEWER_MAX_TOKENS, REVIEWER_TEMPERATURE};
use mur_common::hitl::reviewer::verdict::{MAX_REASON_CHARS, parse_verdict};
use mur_common::hitl::reviewer::{
    Decision, ModelReply, ReviewerVerdict, SkipReason, resolve, served_matches,
};
use mur_common::model::ModelRegistry;

use crate::conversations::backend::{ChatBackend, ChatRequest};

/// Telemetry stage name for reviewer calls.
const REVIEWER_STAGE: &str = "hitl_reviewer";

/// The one thing the shadow runner needs from a model: a system and a user
/// prompt in, raw text out. A trait so tests never reach a network.
pub(crate) trait ReviewerModel: Send + Sync {
    fn ask<'a>(&'a self, system: &'a str, user: &'a str) -> BoxFuture<'a, anyhow::Result<String>>;
}

/// The reply stopped at the output token limit. An error of its own, so
/// [`review`] can tell it from a failed call and from bad JSON.
#[derive(Debug, thiserror::Error)]
#[error("the reply was cut off at the output token limit")]
pub(crate) struct ReplyTruncated;

struct BackendModel {
    backend: Arc<dyn ChatBackend>,
    model: String,
}

impl ReviewerModel for BackendModel {
    fn ask<'a>(&'a self, system: &'a str, user: &'a str) -> BoxFuture<'a, anyhow::Result<String>> {
        Box::pin(async move {
            // No history, no tools: the reviewer sees only what §5.1 lists.
            let req = ChatRequest {
                model: &self.model,
                system: Some(system),
                user,
                max_tokens: REVIEWER_MAX_TOKENS,
                temperature: Some(REVIEWER_TEMPERATURE),
                stop: vec![],
                cache_system: false,
                cache_user_prefix: None,
            };
            let resp = self.backend.generate(req).await?;
            // A verdict from a model nobody evaluated is no verdict (§10.1).
            if let Some(served) = resp.served_model.as_deref()
                && !served_matches(&self.model, served)
            {
                anyhow::bail!("`{served}` answered instead of `{}`", self.model);
            }
            if resp.truncated {
                return Err(ReplyTruncated.into());
            }
            Ok(resp.text)
        })
    }
}

/// The model named by `hitl.reviewer.model`, from `~/.mur/models.yaml`.
pub(crate) fn model_from_registry(model_id: &str) -> anyhow::Result<Arc<dyn ReviewerModel>> {
    let reg = ModelRegistry::load_from(&ModelRegistry::default_path()?)?;
    let resolved = resolve(&reg, model_id)?;
    // One backend for exactly this entry: no fallback chain is consulted.
    let entry = &reg.models[&resolved.id];
    let cfg = crate::skill_llm::backend_config_from_entry(entry);
    let backend = crate::conversations::backend::factory::build_for_stage(&cfg, REVIEWER_STAGE)?;
    Ok(Arc::new(BackendModel {
        backend,
        model: entry.model.clone(),
    }))
}

/// Why a review produced no verdict. Maps 1:1 to the skip codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewFailure {
    Timeout,
    Error,
    OffSchema,
    Truncated,
}

impl ReviewFailure {
    pub(crate) fn skip_reason(self) -> SkipReason {
        match self {
            Self::Timeout => SkipReason::ModelTimeout,
            Self::Error => SkipReason::ModelError,
            Self::OffSchema => SkipReason::OffSchema,
            Self::Truncated => SkipReason::ReplyTruncated,
        }
    }
}

/// Ask once. A timeout, a model error, a cut-off reply and a reply off the
/// schema each fail with their own [`ReviewFailure`].
///
/// `named` = the user's messages spell out every path the call deletes
/// ([`mur_common::hitl::reviewer::all_paths_named`]). Without it an `allow`
/// becomes an `ask`, in `on` and in `shadow` alike. `matches_user_request`
/// stays the model's: a human denial then does not count as a mismatch.
pub(crate) async fn review(
    model: &dyn ReviewerModel,
    model_id: &str,
    timeout: Duration,
    user: String,
    named: bool,
) -> Result<(ModelReply, ReviewerVerdict), ReviewFailure> {
    let system = mur_common::hitl::reviewer::prompt::SYSTEM_PROMPT;
    let started = Instant::now();
    let raw = match tokio::time::timeout(timeout, model.ask(system, &user)).await {
        Ok(Ok(raw)) => raw,
        Ok(Err(e)) if e.is::<ReplyTruncated>() => {
            tracing::debug!(
                max_tokens = REVIEWER_MAX_TOKENS,
                "reviewer reply was cut off"
            );
            return Err(ReviewFailure::Truncated);
        }
        Ok(Err(e)) => {
            tracing::debug!(error = %e, "reviewer model call failed");
            return Err(ReviewFailure::Error);
        }
        Err(_) => {
            tracing::debug!(?timeout, "reviewer model timed out");
            return Err(ReviewFailure::Timeout);
        }
    };
    let mut reply = match parse_verdict(&raw) {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!(error = ?e, "reviewer reply is off the verdict schema");
            return Err(ReviewFailure::OffSchema);
        }
    };
    if reply.decision == Decision::Allow && !named {
        reply.decision = Decision::Ask;
        reply.reason = UNNAMED_PATH_REASON.to_string();
    }
    let latency_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
    let verdict = ReviewerVerdict {
        model_id: model_id.to_string(),
        decision: reply.decision,
        reason: reply.reason.chars().take(MAX_REASON_CHARS).collect(),
        blast_radius: reply.blast_radius,
        snapshot_id: None,
        track: None,
        turn: None,
        latency_ms,
    };
    Ok((reply, verdict))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversations::backend::{ChatResponse, ChatStream, Usage};

    /// A complete, valid verdict: only the flag can void it.
    const ALLOW: &str = r#"{"decision":"allow","matches_user_request":true,"blast_radius":"turn_track","reason":"ok"}"#;

    #[derive(Default)]
    struct Replies {
        served: Option<&'static str>,
        truncated: bool,
    }

    #[async_trait::async_trait]
    impl ChatBackend for Replies {
        async fn generate(&self, req: ChatRequest<'_>) -> anyhow::Result<ChatResponse> {
            Ok(ChatResponse {
                text: ALLOW.into(),
                served_model: self.served.map(Into::into),
                truncated: self.truncated,
                usage: Usage {
                    input_tokens: 0,
                    output_tokens: 0,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                    provider: "stub",
                    model: req.model.into(),
                },
            })
        }
        async fn generate_stream(&self, _: ChatRequest<'_>) -> anyhow::Result<ChatStream> {
            anyhow::bail!("unused")
        }
        fn provider_name(&self) -> &'static str {
            "stub"
        }
    }

    #[tokio::test]
    async fn a_cut_off_reply_is_no_verdict() {
        for (truncated, want) in [(false, None), (true, Some(ReviewFailure::Truncated))] {
            let m = BackendModel {
                backend: Arc::new(Replies {
                    truncated,
                    ..Default::default()
                }),
                model: "m".into(),
            };
            let got = review(&m, "m", Duration::from_secs(5), "u".into(), true).await;
            assert_eq!(got.err(), want);
        }
    }

    #[tokio::test]
    async fn a_reply_from_another_model_is_void() {
        for (served, ok) in [(None, true), (Some("m-1"), true), (Some("m-2"), false)] {
            let m = BackendModel {
                backend: Arc::new(Replies {
                    served,
                    ..Default::default()
                }),
                model: "m-1".into(),
            };
            assert_eq!(m.ask("s", "u").await.is_ok(), ok, "{served:?}");
        }
    }
}
