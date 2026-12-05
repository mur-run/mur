//! The shadow runner (spec §9, CLI half): for an eligible gate the human is
//! about to see, ask the reviewer model what it would have decided and record
//! that as audit evidence through `hitl/shadow_verdict`. Every other in-scope
//! gate it sees gets a `hitl/shadow_skip` record with a reason code
//! (shadow-skip spec §6.4), so coverage is countable.
//!
//! Shadow decides nothing. It never sends `tool/hitl_respond`, never touches
//! `app.hitl`, and every failure is a `debug!` line: the human's prompt is
//! the only thing that settles the gate.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use mur_common::hitl::reviewer::prompt::{PromptInput, user_prompt};
use mur_common::hitl::reviewer::{ReviewerMode, SkipReason};
use mur_common::hitl::tool_tier::classify_with_trigger;
use serde_json::{Value, json};

use super::client::{ReviewerModel, model_from_registry, review};
use crate::cmd::agent::cli::app::App;
use crate::cmd::agent::cli::stream::{HitlRequest, with_approval_token};

/// Where a finished verdict goes. The real sink dials the attached agent;
/// tests record instead.
pub(crate) trait ShadowSink: Send + Sync {
    fn send_verdict(&self, params: Value) -> BoxFuture<'_, anyhow::Result<()>>;
    fn send_skip(&self, params: Value) -> BoxFuture<'_, anyhow::Result<()>>;
}

struct DialSink {
    home: PathBuf,
    agent: String,
}

impl DialSink {
    fn send(&self, method: &'static str, params: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        let (home, agent) = (self.home.clone(), self.agent.clone());
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                crate::a2a_dial::dial_method(
                    &home,
                    &agent,
                    method,
                    params,
                    crate::a2a_dial::DialMode::RequireRunning,
                )
            })
            .await??;
            Ok(())
        })
    }
}

impl ShadowSink for DialSink {
    fn send_verdict(&self, params: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        self.send(mur_common::hitl::HITL_SHADOW_VERDICT_METHOD, params)
    }

    fn send_skip(&self, params: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        self.send(mur_common::hitl::HITL_SHADOW_SKIP_METHOD, params)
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

/// What the shadow runner does with one gate (shadow-skip spec §6.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShadowPlan {
    /// Ask the model, against these trusted messages.
    Review(Vec<String>),
    /// Record a skip. `None` = the runtime excluded the call and records its
    /// own reason; the CLI sends the id only.
    Skip(Option<SkipReason>),
    /// No record: shadow is not running, the gate was already handled, or
    /// the call is out of scope (or from a runtime that does not say).
    Nothing,
}

/// Decide what to do with a gate the human is about to see. The checks on
/// an eligible call run in a fixed order; the first failure is the code.
pub(crate) fn shadow_plan(app: &App, task_id: &str, req: &HitlRequest) -> ShadowPlan {
    let r = &app.reviewer;
    if !r.enabled || r.mode != ReviewerMode::Shadow || r.shadow.done.contains(&req.hitl_id) {
        return ShadowPlan::Nothing;
    }
    if req.reviewer_ineligible.is_some() {
        return ShadowPlan::Skip(None);
    }
    if !req.reviewer_eligible {
        return ShadowPlan::Nothing;
    }
    let skip = |why| ShadowPlan::Skip(Some(why));
    if r.config.as_ref().and_then(|c| c.model.as_ref()).is_none() {
        return skip(SkipReason::NoModel);
    }
    if app.cwd.is_none() {
        return skip(SkipReason::NoCwd);
    }
    if input_needs_redaction(&req.tool_input) {
        return skip(SkipReason::InputRedacted);
    }
    match r.trusted_messages(task_id) {
        Some(msgs) => ShadowPlan::Review(msgs),
        None => skip(SkipReason::UntrustedOrigin),
    }
}

/// Act on [`shadow_plan`]. Fire-and-forget either way: nothing here can
/// reach the human's prompt.
pub(crate) fn run_shadow(app: &mut App, task_id: &str, req: &HitlRequest, plan: ShadowPlan) {
    match plan {
        ShadowPlan::Nothing => {}
        ShadowPlan::Skip(reason) => spawn_skip(app, &req.hitl_id, reason),
        ShadowPlan::Review(msgs) => spawn_shadow(app, task_id, req, msgs),
    }
}

fn sink(app: &App) -> Arc<dyn ShadowSink> {
    app.reviewer.shadow.seams.sink.clone().unwrap_or_else(|| {
        Arc::new(DialSink {
            home: app.home.clone(),
            agent: app.agent.clone(),
        })
    })
}

fn skip_params(home: &std::path::Path, hitl_id: &str, reason: Option<SkipReason>) -> Value {
    let mut params = json!({ "hitl_id": hitl_id });
    if let Some(r) = reason {
        params["reason"] = json!(r);
    }
    with_approval_token(home, &mut params);
    params
}

async fn send_skip(sink: &dyn ShadowSink, params: Value) {
    if let Err(e) = sink.send_skip(params).await {
        tracing::debug!(error = %e, "shadow skip not recorded");
    }
}

fn spawn_skip(app: &mut App, hitl_id: &str, reason: Option<SkipReason>) {
    app.reviewer.shadow.done.insert(hitl_id.to_string());
    let sink = sink(app);
    let params = skip_params(&app.home, hitl_id, reason);
    tracing::debug!(%hitl_id, ?reason, "shadow-skipping gate");
    tokio::spawn(async move { send_skip(sink.as_ref(), params).await });
}

/// Review `req` in the background and record the verdict, or a skip when the
/// model gives none. Call only after [`shadow_plan`] returned `Review`.
fn spawn_shadow(app: &mut App, task_id: &str, req: &HitlRequest, msgs: Vec<String>) {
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
    let sink = sink(app);
    let home = app.home.clone();
    let hitl_id = req.hitl_id.clone();
    let timeout = cfg.timeout();
    tracing::debug!(%task_id, %hitl_id, "shadow-reviewing gate");
    tokio::spawn(async move {
        let skip = |why| skip_params(&home, &hitl_id, Some(why));
        let model = match model
            .map(Ok)
            .unwrap_or_else(|| model_from_registry(&model_id))
        {
            Ok(m) => m,
            Err(e) => {
                tracing::debug!(error = %e, "reviewer model unavailable; no shadow verdict");
                return send_skip(sink.as_ref(), skip(SkipReason::ModelUnavailable)).await;
            }
        };
        let (reply, v) = match review(model.as_ref(), &model_id, timeout, user).await {
            Ok(r) => r,
            Err(f) => return send_skip(sink.as_ref(), skip(f.skip_reason())).await,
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
