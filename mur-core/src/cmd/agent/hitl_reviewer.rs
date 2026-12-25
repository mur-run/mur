//! `mur agent hitl <agent> undo` and `… reviewer status` (reviewer spec §6, §8).

use std::path::Path;

use anyhow::Result;
use mur_common::hitl::reviewer::breaker::HitlReviewerBreakerTripped;
use mur_common::hitl::reviewer::config;
use serde_json::json;

use super::cli::stream::with_approval_token;
use super::hitl_releases::{read_log, signed};
use super::{load_profile_at, resolve_mur_home};
use crate::a2a_dial::{DialMode, canonicalize_agent_name, dial_method};
use crate::cli::AgentHitlReviewerAction;

pub async fn dispatch_reviewer(agent: &str, action: AgentHitlReviewerAction) -> Result<()> {
    match action {
        AgentHitlReviewerAction::Status => cmd_reviewer_status(agent),
        AgentHitlReviewerAction::Eval { model_id } => super::cmd_hitl_eval(&model_id).await,
        AgentHitlReviewerAction::Baseline { disposable, json } => {
            super::cmd_hitl_baseline(agent, disposable.as_deref(), json)
        }
    }
}

pub fn cmd_hitl_undo(agent: &str, hitl_id: &str) -> Result<()> {
    let home = resolve_mur_home()?;
    let name = canonicalize_agent_name(&home, agent);
    let mut p = json!({ "hitl_id": hitl_id });
    with_approval_token(&home, &mut p);
    dial_method(
        &home,
        &name,
        mur_common::hitl::HITL_UNDO_METHOD,
        p,
        DialMode::RequireRunning,
    )?;
    println!("restored; the reviewer is now off for '{name}'");
    Ok(())
}

fn cmd_reviewer_status(agent: &str) -> Result<()> {
    let home = resolve_mur_home()?;
    let name = canonicalize_agent_name(&home, agent);
    print!("{}", status(&home, &name)?);
    Ok(())
}

fn status(home: &Path, agent: &str) -> Result<String> {
    let (_, profile) = load_profile_at(home, agent)?;
    let global = mur_common::config::Config::load_or_default(&home.join("config.yaml"));
    let Some(cfg) = config::resolved(&profile.hitl, &global) else {
        return Ok("reviewer: off (not configured)\n".into());
    };
    let word = |m| {
        serde_json::to_value(m)
            .ok()
            .and_then(|v| v.as_str().map(String::from))
    };
    let (mode, why) = config::mode_in_force(Some(&cfg), home);
    let mut out = format!("mode:   {}", word(mode).unwrap_or_default());
    if mode != cfg.mode {
        out += &format!(" (configured: {})", word(cfg.mode).unwrap_or_default());
    }
    out.push('\n');
    if let Some(why) = why {
        out += &format!("why:    {why}\n");
    }
    let Some(model) = &cfg.model else {
        return Ok(out);
    };
    out += &format!("model:  {model}\n");
    out += "sent:   your first message and this turn's, the command, and its directories; \
            secrets are redacted\n";
    out += &match cfg.checkpoint_cap_bytes {
        Some(b) => format!("undo:   up to {b} bytes per release\n"),
        None => "undo:   hitl.reviewer.checkpoint_cap_bytes is not set, so nothing is released\n"
            .to_string(),
    };
    let trips = match read_log(home, agent)? {
        None => Vec::new(),
        Some(log) => signed(&log.channel_id, &log.events, &log.pubkey)
            .filter_map(|e| HitlReviewerBreakerTripped::from_payload(&e.payload).map(|t| (e.ts, t)))
            .filter(|(_, t)| t.applies_to(agent, model))
            .collect(),
    };
    out += &match trips.last() {
        None => "breaker: not tripped\n".to_string(),
        Some((at, t)) => format!(
            "breaker: TRIPPED {} ({}); the reviewer is not called\n",
            at.format("%Y-%m-%d %H:%M"),
            word_of(t.trigger)
        ),
    };
    Ok(out)
}

fn word_of(t: mur_common::hitl::reviewer::breaker::BreakerTrigger) -> String {
    serde_json::to_value(t)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}
