//! The shadow runner (spec §9, CLI half): for an eligible gate the human is
//! about to see, ask the reviewer model what it would have decided and record
//! that as audit evidence through `hitl/shadow_verdict`.
//!
//! Shadow decides nothing. It never sends `tool/hitl_respond`, never touches
//! `app.hitl`, and every failure is a `debug!` line: the human's prompt is
//! the only thing that settles the gate.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use mur_common::hitl::reviewer::ReviewerMode;
use mur_common::hitl::reviewer::prompt::{PromptInput, user_prompt};
use mur_common::hitl::tool_tier::classify_with_trigger;
use serde_json::{Value, json};

use super::client::{ReviewerModel, model_from_registry, review};
use crate::cmd::agent::cli::app::App;
use crate::cmd::agent::cli::stream::{HitlRequest, with_approval_token};

/// Where a finished verdict goes. The real sink dials the attached agent;
/// tests record instead.
pub(crate) trait ShadowSink: Send + Sync {
    fn send_verdict(&self, params: Value) -> BoxFuture<'_, anyhow::Result<()>>;
}

struct DialSink {
    home: PathBuf,
    agent: String,
}

impl ShadowSink for DialSink {
    fn send_verdict(&self, params: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        let (home, agent) = (self.home.clone(), self.agent.clone());
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                crate::a2a_dial::dial_method(
                    &home,
                    &agent,
                    mur_common::hitl::HITL_SHADOW_VERDICT_METHOD,
                    params,
                    crate::a2a_dial::DialMode::RequireRunning,
                )
            })
            .await??;
            Ok(())
        })
    }
}

/// Test injection points. Both `None` in production: the model comes from
/// `models.yaml` and verdicts are dialled to the agent.
#[derive(Default)]
pub(crate) struct ShadowSeams {
    pub model: Option<Arc<dyn ReviewerModel>>,
    pub sink: Option<Arc<dyn ShadowSink>>,
}

impl std::fmt::Debug for ShadowSeams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShadowSeams")
            .field("model", &self.model.is_some())
            .field("sink", &self.sink.is_some())
            .finish()
    }
}

/// Per-session shadow state: the seams, and the gates already shadowed.
#[derive(Debug, Default)]
pub(crate) struct ShadowState {
    pub seams: ShadowSeams,
    /// A gate can be shown more than once (queued, then promoted); it is
    /// reviewed once.
    done: HashSet<String>,
}

/// True when the input carries something the redactors would hide: the
/// model cannot judge an argument it is not shown (§5.1).
fn input_needs_redaction(input: &Value) -> bool {
    let s = input.to_string();
    mur_common::redact::redact_secrets(&s) != s || mur_common::redact::redact_credentials(&s) != s
}

/// The trusted messages to review this gate against, or `None` when it must
/// not be shadowed: reviewer off, not the TUI, not eligible, not a typed
/// turn, already reviewed, or an input the redactors would change.
pub(crate) fn should_shadow(app: &App, task_id: &str, req: &HitlRequest) -> Option<Vec<String>> {
    let r = &app.reviewer;
    if !r.enabled || r.mode != ReviewerMode::Shadow || !req.reviewer_eligible {
        return None;
    }
    r.config.as_ref()?.model.as_ref()?;
    app.cwd.as_ref()?;
    if r.shadow.done.contains(&req.hitl_id) || input_needs_redaction(&req.tool_input) {
        return None;
    }
    r.trusted_messages(task_id)
}

/// Review `req` in the background and record the verdict. Call only after
/// [`should_shadow`] returned `msgs`.
pub(crate) fn spawn_shadow(app: &mut App, task_id: &str, req: &HitlRequest, msgs: Vec<String>) {
    let (Some(cfg), Some(cwd)) = (app.reviewer.config.clone(), app.cwd.clone()) else {
        return;
    };
    let Some(model_id) = cfg.model.clone() else {
        return;
    };
    app.reviewer.shadow.done.insert(req.hitl_id.clone());
    let (static_tier, trigger) = classify_with_trigger(&req.tool_name, Some(&req.tool_input));
    // Known gap, and a PR-2 merge condition (plan "PR-2 merge conditions"):
    // the CLI does not know the turn's track root, so the prompt states an
    // unverified value. The runtime redirects the turn's cwd into the track,
    // so the cwd is under it. PR-2 sends the root on the wire; `on` must not
    // ship while this is still the cwd.
    let user = user_prompt(&PromptInput {
        user_messages: &msgs,
        tool: &req.tool_name,
        input: &req.tool_input,
        static_tier,
        trigger: trigger.as_deref(),
        cwd: &cwd,
        track_root: &cwd,
    });
    let model = app.reviewer.shadow.seams.model.clone();
    let sink = app.reviewer.shadow.seams.sink.clone().unwrap_or_else(|| {
        Arc::new(DialSink {
            home: app.home.clone(),
            agent: app.agent.clone(),
        })
    });
    let home = app.home.clone();
    let hitl_id = req.hitl_id.clone();
    let timeout = cfg.timeout();
    tracing::debug!(%task_id, %hitl_id, "shadow-reviewing gate");
    tokio::spawn(async move {
        let model = match model
            .map(Ok)
            .unwrap_or_else(|| model_from_registry(&model_id))
        {
            Ok(m) => m,
            Err(e) => {
                tracing::debug!(error = %e, "reviewer model unavailable; no shadow verdict");
                return;
            }
        };
        let Some((reply, v)) = review(model.as_ref(), &model_id, timeout, user).await else {
            return;
        };
        let mut params = json!({
            "hitl_id": hitl_id,
            "model_id": v.model_id,
            "decision": v.decision,
            "matches_user_request": reply.matches_user_request,
            "blast_radius": v.blast_radius,
            "reason": v.reason,
            "latency_ms": v.latency_ms,
        });
        with_approval_token(&home, &mut params);
        if let Err(e) = sink.send_verdict(params).await {
            tracing::debug!(error = %e, "shadow verdict not recorded");
        }
    });
}
