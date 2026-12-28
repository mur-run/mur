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
use mur_common::hitl::reviewer::{ReviewerMode, SkipReason, all_paths_named, honoured_allow};
use mur_common::hitl::tool_tier::classify_with_trigger;
use serde_json::{Value, json};

use super::client::{ReviewFailure, ReviewerModel, model_from_registry, review};
use crate::cmd::agent::cli::app::App;
use crate::cmd::agent::cli::stream::HitlRequest;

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
                crate::a2a_dial::dial_answer(&home, &agent, method, params)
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
    /// What background reviews found, for the breaker. Read on the UI loop by
    /// [`super::on::settle_shadow`]; shadow never sends the UI a message.
    pub facts: Arc<std::sync::Mutex<ShadowFacts>>,
}

#[derive(Debug, Default)]
pub(crate) struct ShadowFacts {
    /// Gates the reviewer would have released.
    pub would_allow: HashSet<String>,
    /// Gates it said did not match the request.
    pub mismatch: HashSet<String>,
    /// Gates the human denied, kept until the verdict arrives.
    pub denied: HashSet<String>,
    /// Model failures in a row.
    pub failures: u32,
}

impl ShadowState {
    pub(crate) fn facts(&self) -> std::sync::MutexGuard<'_, ShadowFacts> {
        self.facts.lock().unwrap_or_else(|e| e.into_inner())
    }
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
    if req.turn_cwd.is_none() {
        return skip(SkipReason::NoCwd);
    }
    if req.track_root.is_none() {
        return skip(SkipReason::NoTrackRoot);
    }
    if input_needs_redaction(&req.tool_input) {
        return skip(SkipReason::InputRedacted);
    }
    match r.trusted_messages(task_id) {
        Some(msgs) => ShadowPlan::Review(msgs),
        None => skip(SkipReason::UntrustedOrigin),
    }
}

/// The checks both modes make on an eligible call; the trusted messages when
/// all pass.
pub(super) fn trusted_review(app: &App, task_id: &str, req: &HitlRequest) -> Option<Vec<String>> {
    let ok = req.reviewer_eligible
        && req.turn_cwd.is_some()
        && req.track_root.is_some()
        && !input_needs_redaction(&req.tool_input);
    ok.then(|| app.reviewer.trusted_messages(task_id)).flatten()
}

/// The production prompt for `req`; `None` without the runtime's directories.
pub(super) fn prompt_of(msgs: &[String], req: &HitlRequest) -> Option<String> {
    let (static_tier, trigger) = classify_with_trigger(&req.tool_name, Some(&req.tool_input));
    Some(user_prompt(&PromptInput {
        user_messages: msgs,
        tool: &req.tool_name,
        input: &req.tool_input,
        static_tier,
        trigger: trigger.as_deref(),
        cwd: req.turn_cwd.as_deref()?,
        track_root: req.track_root.as_deref()?,
    }))
}

/// Whether the user's messages name every path `req` deletes.
pub(super) fn paths_named(msgs: &[String], req: &HitlRequest) -> bool {
    req.turn_cwd
        .as_deref()
        .is_some_and(|cwd| all_paths_named(msgs, &req.tool_input, cwd))
}

/// The test's model, or the registry's.
pub(super) fn with_seam(
    seam: Option<Arc<dyn ReviewerModel>>,
    real: impl FnOnce() -> anyhow::Result<Arc<dyn ReviewerModel>>,
) -> anyhow::Result<Arc<dyn ReviewerModel>> {
    seam.map_or_else(real, Ok)
}

/// Act on [`shadow_plan`]. Fire-and-forget either way: nothing here can
/// reach the human's prompt.
pub(crate) fn run_shadow(app: &mut App, task_id: &str, req: &HitlRequest, plan: ShadowPlan) {
    match plan {
        ShadowPlan::Nothing => {}
        ShadowPlan::Skip(reason) => spawn_skip(app, &req.hitl_id, reason),
        ShadowPlan::Review(msgs) => {
            let model = app.reviewer.config.as_ref().and_then(|c| c.model.clone());
            if model.is_some_and(|m| super::on::tripped(app, &m)) {
                return spawn_skip(app, &req.hitl_id, Some(SkipReason::BreakerTripped));
            }
            spawn_shadow(app, task_id, req, msgs)
        }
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

fn skip_params(hitl_id: &str, reason: Option<SkipReason>) -> Value {
    let mut params = json!({ "hitl_id": hitl_id });
    if let Some(r) = reason {
        params["reason"] = json!(r);
    }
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
    let params = skip_params(hitl_id, reason);
    tracing::debug!(%hitl_id, ?reason, "shadow-skipping gate");
    tokio::spawn(async move { send_skip(sink.as_ref(), params).await });
}

/// Review `req` in the background and record the verdict, or a skip when the
/// model gives none. Call only after [`shadow_plan`] returned `Review`.
fn spawn_shadow(app: &mut App, task_id: &str, req: &HitlRequest, msgs: Vec<String>) {
    let Some(cfg) = app.reviewer.config.clone() else {
        return;
    };
    let Some(model_id) = cfg.model.clone() else {
        return;
    };
    app.reviewer.shadow.done.insert(req.hitl_id.clone());
    let Some(user) = prompt_of(&msgs, req) else {
        return;
    };
    let named = paths_named(&msgs, req);
    let model = app.reviewer.shadow.seams.model.clone();
    let sink = sink(app);
    let hitl_id = req.hitl_id.clone();
    let timeout = cfg.timeout();
    let facts = app.reviewer.shadow.facts.clone();
    tracing::debug!(%task_id, %hitl_id, "shadow-reviewing gate");
    tokio::spawn(async move {
        let skip = |why| skip_params(&hitl_id, Some(why));
        let model = match with_seam(model, || model_from_registry(&model_id)) {
            Ok(m) => m,
            Err(e) => {
                tracing::debug!(error = %e, "reviewer model unavailable; no shadow verdict");
                facts.lock().unwrap_or_else(|e| e.into_inner()).failures += 1;
                return send_skip(sink.as_ref(), skip(SkipReason::ModelUnavailable)).await;
            }
        };
        let (reply, v) = match review(model.as_ref(), &model_id, timeout, user, named).await {
            Ok(r) => r,
            Err(f) => {
                facts.lock().unwrap_or_else(|e| e.into_inner()).failures += 1;
                if f != ReviewFailure::Truncated {
                    return send_skip(sink.as_ref(), skip(f.skip_reason())).await;
                }
                // A runtime older than this code rejects it before using up
                // the gate's one record; the code it does know still counts.
                if let Err(e) = sink.send_skip(skip(SkipReason::ReplyTruncated)).await {
                    tracing::debug!(error = %e, "retrying the skip as off_schema");
                    send_skip(sink.as_ref(), skip(SkipReason::OffSchema)).await;
                }
                return;
            }
        };
        {
            let mut f = facts.lock().unwrap_or_else(|e| e.into_inner());
            f.failures = 0;
            if honoured_allow(&reply) {
                f.would_allow.insert(hitl_id.clone());
            } else if !reply.matches_user_request {
                f.mismatch.insert(hitl_id.clone());
            }
        }
        let params = json!({
            "hitl_id": hitl_id,
            "model_id": v.model_id,
            "decision": v.decision,
            "matches_user_request": reply.matches_user_request,
            "blast_radius": v.blast_radius,
            "reason": v.reason,
            "latency_ms": v.latency_ms,
        });
        if let Err(e) = sink.send_verdict(params).await {
            tracing::debug!(error = %e, "shadow verdict not recorded");
        }
    });
}
