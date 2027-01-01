//! `hitl.reviewer.mode: on` (spec §3, §5.1a): ask the reviewer before the
//! human. Its `allow` is offered to the runtime, which decides on its own
//! state whether it may release the call; everything else opens the panel.

use mur_common::hitl::TOOL_HITL_RESPOND_METHOD;
use mur_common::hitl::reviewer::breaker::{BreakerTrigger, HitlReviewerBreakerTripped};
use mur_common::hitl::reviewer::{BlastRadius, Decision, ReviewerMode, honoured_allow};
use mur_common::hitl::surface::REVIEWER_SURFACE;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::client::{model_from_registry, review};
use super::shadow::{paths_named, prompt_of, trusted_review, with_seam};
use crate::a2a_dial::dial_answer;
use crate::cmd::agent::cli::app::App;
use crate::cmd::agent::cli::stream::{HitlRequest, StreamMsg, hitl_respond_params};

/// Shown when a message sent mid-turn voids the reviewer's `allow`.
const STEERED_REASON: &str = "something was typed or sent into this turn after the reviewer looked";

/// How a review ended, back on the UI loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewOutcome {
    /// The runtime took the release; the call is settled.
    Released,
    /// The human decides. `why` is the reviewer's reason, if it gave one.
    Human { why: Option<String>, mismatch: bool },
    /// The model gave no usable verdict; the human decides.
    Failed,
}

/// Start a review of a gate no auto lane settled. `false` = not the
/// reviewer's call; open the panel now.
pub(crate) fn start(
    app: &mut App,
    task_id: &str,
    req: &HitlRequest,
    tx: &mpsc::Sender<StreamMsg>,
) -> bool {
    let r = &app.reviewer;
    if !r.enabled || r.mode != ReviewerMode::On || r.on.done.contains(&req.hitl_id) {
        return false;
    }
    let Some(cfg) = r.config.clone() else {
        return false;
    };
    let (Some(model_id), Some(msgs)) = (cfg.model.clone(), trusted_review(app, task_id, req))
    else {
        return false;
    };
    if tripped(app, &model_id) || !runtime_checks_releases(&app.home, &app.agent) {
        return false;
    }
    let Some(user) = prompt_of(&msgs, req) else {
        return false;
    };
    let named = paths_named(&msgs, req);
    app.reviewer.on.done.insert(req.hitl_id.clone());
    let seam = app.reviewer.shadow.seams.model.clone();
    let steered = app.reviewer.steered();
    let (home, agent, tx) = (app.home.clone(), app.agent.clone(), tx.clone());
    let asked = model_id.clone();
    let (task_id, req, timeout) = (task_id.to_string(), req.clone(), cfg.timeout());
    tokio::spawn(async move {
        let outcome = match with_seam(seam, || model_from_registry(&model_id)) {
            Err(_) => ReviewOutcome::Failed,
            Ok(model) => match review(model.as_ref(), &model_id, timeout, user, named).await {
                Err(_) => ReviewOutcome::Failed,
                Ok((reply, _)) if !honoured_allow(&reply) => ReviewOutcome::Human {
                    why: Some(reply.reason),
                    mismatch: !reply.matches_user_request,
                },
                Ok(_) if steered.contains(&task_id) => ReviewOutcome::Human {
                    why: Some(STEERED_REASON.into()),
                    mismatch: false,
                },
                Ok((reply, v)) => {
                    let mut p =
                        hitl_respond_params(&req.hitl_id, true, REVIEWER_SURFACE, &req.shown());
                    p["reviewer_verdict"] = verdict_param(&model_id, v.latency_ms, &reply.reason);
                    let sent = tokio::task::spawn_blocking(move || {
                        dial_answer(&home, &agent, TOOL_HITL_RESPOND_METHOD, p)
                    })
                    .await;
                    match sent {
                        Ok(Ok(_)) => ReviewOutcome::Released,
                        _ => ReviewOutcome::Human {
                            why: None,
                            mismatch: false,
                        },
                    }
                }
            },
        };
        let _ = tx
            .send(StreamMsg::Reviewed {
                task_id,
                req: Box::new(req),
                model: asked,
                outcome,
            })
            .await;
    });
    true
}

/// Whether the running agent rechecks and checkpoints a release. An older
/// runtime serves `tool/hitl_respond` too, but would run the call on the
/// reviewer's word alone, so it is never offered one.
fn runtime_checks_releases(home: &std::path::Path, agent: &str) -> bool {
    std::fs::read(home.join("agents").join(agent).join("running.lock"))
        .ok()
        .and_then(|b| serde_json::from_slice::<mur_common::agent::LockFile>(&b).ok())
        .is_some_and(|l| l.proto_version >= mur_common::build::HITL_RELEASE_MIN_PROTO)
}

/// Only an honoured allow is ever sent, so three of the fields are fixed.
fn verdict_param(model_id: &str, latency_ms: u32, reason: &str) -> Value {
    json!({
        "model_id": model_id,
        "decision": Decision::Allow,
        "matches_user_request": true,
        "blast_radius": BlastRadius::TurnTrack,
        "reason": reason,
        "latency_ms": latency_ms,
    })
}

/// The signed trips are read before every review, so `/new` or a relaunch
/// clears nothing. A log that cannot be read counts as tripped.
pub(super) fn tripped(app: &mut App, model: &str) -> bool {
    if app.reviewer.on.tripped {
        return true;
    }
    let on_record = match crate::cmd::agent::hitl_releases::read_log(&app.home, &app.agent) {
        Ok(None) => false,
        Ok(Some(log)) => {
            crate::cmd::agent::hitl_releases::signed(&log.channel_id, &log.events, &log.pubkey)
                .filter_map(|e| HitlReviewerBreakerTripped::from_payload(&e.payload))
                .any(|t| t.applies_to(&app.agent, model))
        }
        Err(_) => true,
    };
    app.reviewer.on.tripped = on_record;
    on_record
}

fn is_current(app: &App, model: &str) -> bool {
    let cfg = app.reviewer.config.as_ref();
    cfg.and_then(|c| c.model.as_deref()) == Some(model)
}

/// Record a trip of the model in the settings and stop reviewing at once.
fn trip(app: &mut App, trigger: BreakerTrigger, hitl_id: Option<&str>) {
    let model = app.reviewer.config.as_ref().and_then(|c| c.model.clone());
    if let Some(model) = model {
        trip_model(app, model, trigger, hitl_id);
    }
}

/// Record a trip of `model`. This session stops only if it still uses it.
fn trip_model(app: &mut App, model: String, trigger: BreakerTrigger, hitl_id: Option<&str>) {
    if is_current(app, &model) {
        app.reviewer.on.tripped = true;
        app.push_system("reviewer switched off for this agent; every risky call asks you again");
    }
    let p = json!({ "model_id": model, "trigger": trigger, "hitl_id": hitl_id });
    let (home, agent) = (app.home.clone(), app.agent.clone());
    tokio::task::spawn_blocking(move || {
        let r = dial_answer(
            &home,
            &agent,
            mur_common::hitl::HITL_REVIEWER_TRIP_METHOD,
            p,
        );
        if let Err(e) = r {
            tracing::warn!(error = %e, "reviewer trip not recorded");
        }
    });
}

/// A call to `model` ended. Counts failures in a row; only they trip here, an
/// `ask` is the reviewer working. The count is about the model in the
/// settings, so a late answer from an earlier one does not touch it.
pub(crate) fn note_result(app: &mut App, model: &str, failed: bool) {
    if !is_current(app, model) {
        return;
    }
    if !failed {
        app.reviewer.on.failures = 0;
        return;
    }
    app.reviewer.on.failures += 1;
    let limit = app
        .reviewer
        .config
        .as_ref()
        .map_or(u32::MAX, |c| c.breaker_failures());
    if app.reviewer.on.failures >= limit && !app.reviewer.on.tripped {
        trip(app, BreakerTrigger::ConsecutiveFailures, None);
    }
}

/// The human denied `hitl_id`; trips if the reviewer called it a mismatch.
pub(crate) fn note_human_deny(app: &mut App, hitl_id: &str) {
    if app.reviewer.mode == ReviewerMode::Shadow {
        app.reviewer
            .shadow
            .facts()
            .denied
            .insert(hitl_id.to_string());
        return settle_shadow(app);
    }
    if let Some(model) = app.reviewer.on.mismatches.remove(hitl_id)
        && !(is_current(app, &model) && app.reviewer.on.tripped)
    {
        let why = BreakerTrigger::HumanDeniedMismatch;
        trip_model(app, model, why, Some(hitl_id));
    }
}

/// Trip on what shadow reviews have found so far. A verdict may land after
/// the human's answer, so this also runs when the next gate arrives.
pub(crate) fn settle_shadow(app: &mut App) {
    if app.reviewer.mode != ReviewerMode::Shadow || app.reviewer.on.tripped {
        return;
    }
    let limit = app
        .reviewer
        .config
        .as_ref()
        .map_or(u32::MAX, |c| c.breaker_failures());
    let found = {
        let f = app.reviewer.shadow.facts();
        let hit = |s: &std::collections::HashSet<String>| s.intersection(&f.denied).next().cloned();
        if let Some(id) = hit(&f.would_allow) {
            Some((BreakerTrigger::HumanDeniedWouldAllow, Some(id)))
        } else if let Some(id) = hit(&f.mismatch) {
            Some((BreakerTrigger::HumanDeniedMismatch, Some(id)))
        } else {
            (f.failures >= limit).then_some((BreakerTrigger::ConsecutiveFailures, None))
        }
    };
    if let Some((trigger, id)) = found {
        trip(app, trigger, id.as_deref());
    }
}
