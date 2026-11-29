//! The reviewer model call (spec §5.2): one fresh, tool-less request per
//! gate, bounded by a timeout, and parsed against the exact verdict schema.
//! Every failure is `None`, which the caller treats as "the human decides".

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use mur_common::hitl::reviewer::verdict::{MAX_REASON_CHARS, parse_verdict};
use mur_common::hitl::reviewer::{ModelReply, ReviewerVerdict};
use mur_common::model::ModelRegistry;

use crate::conversations::backend::{ChatBackend, ChatRequest};

/// Telemetry stage name for reviewer calls.
const REVIEWER_STAGE: &str = "hitl_reviewer";
/// The verdict is one short JSON object; anything longer is a parse error.
pub(crate) const REVIEWER_MAX_TOKENS: u32 = 256;

/// The one thing the shadow runner needs from a model: a system and a user
/// prompt in, raw text out. A trait so tests never reach a network.
pub(crate) trait ReviewerModel: Send + Sync {
    fn ask<'a>(&'a self, system: &'a str, user: &'a str) -> BoxFuture<'a, anyhow::Result<String>>;
}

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
                temperature: Some(0.0),
                stop: vec![],
                cache_system: false,
                cache_user_prefix: None,
            };
            Ok(self.backend.generate(req).await?.text)
        })
    }
}

/// The model named by `hitl.reviewer.model`, from `~/.mur/models.yaml`.
pub(crate) fn model_from_registry(model_id: &str) -> anyhow::Result<Arc<dyn ReviewerModel>> {
    let reg = ModelRegistry::load_from(&ModelRegistry::default_path()?)?;
    let entry = reg
        .models
        .get(model_id)
        .ok_or_else(|| anyhow::anyhow!("model `{model_id}` is not in models.yaml"))?;
    let cfg = crate::skill_llm::backend_config_from_entry(entry);
    let backend = crate::conversations::backend::factory::build_for_stage(&cfg, REVIEWER_STAGE)?;
    Ok(Arc::new(BackendModel {
        backend,
        model: entry.model.clone(),
    }))
}

/// Ask once. `None` on a timeout, a model error or a reply off the schema.
pub(crate) async fn review(
    model: &dyn ReviewerModel,
    model_id: &str,
    timeout: Duration,
    user: String,
) -> Option<(ModelReply, ReviewerVerdict)> {
    let system = mur_common::hitl::reviewer::prompt::SYSTEM_PROMPT;
    let started = Instant::now();
    let raw = match tokio::time::timeout(timeout, model.ask(system, &user)).await {
        Ok(Ok(raw)) => raw,
        Ok(Err(e)) => {
            tracing::debug!(error = %e, "reviewer model call failed");
            return None;
        }
        Err(_) => {
            tracing::debug!(?timeout, "reviewer model timed out");
            return None;
        }
    };
    let reply = match parse_verdict(&raw) {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!(error = ?e, "reviewer reply is off the verdict schema");
            return None;
        }
    };
    let latency_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
    let verdict = ReviewerVerdict {
        model_id: model_id.to_string(),
        decision: reply.decision,
        reason: reply.reason.chars().take(MAX_REASON_CHARS).collect(),
        blast_radius: reply.blast_radius,
        snapshot_id: None,
        latency_ms,
    };
    Some((reply, verdict))
}
