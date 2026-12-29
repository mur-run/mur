//! `mur agent hitl <agent> undo` and `… reviewer-status` (reviewer spec §6, §8).

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use mur_agent_runtime::hitl::store::ChannelDecisionStore;
use mur_common::hitl::reviewer::breaker::{BreakerTrigger, HitlReviewerBreakerTripped};
use mur_common::hitl::reviewer::config;
use mur_common::identity::AgentIdentity;
use mur_common::lock_file::{SentinelProbe, probe_sentinel};
use serde_json::json;

use super::hitl_releases::{read_log, signed};
use super::{load_profile_at, resolve_mur_home};
use crate::a2a_dial::{canonicalize_agent_name, dial_answer};

pub fn cmd_hitl_undo(agent: &str, hitl_id: &str, force: bool) -> Result<()> {
    let home = resolve_mur_home()?;
    let name = canonicalize_agent_name(&home, agent);
    let p = json!({ "hitl_id": hitl_id, "force": force });
    dial_answer(&home, &name, mur_common::hitl::HITL_UNDO_METHOD, p)?;
    println!("restored; the reviewer is now off for '{name}'");
    Ok(())
}

/// Undoing a whole turn undoes the reviewer's releases in it, so it trips the
/// breaker like `hitl undo` does (spec §8). Returns what to tell the user;
/// nothing when the reviewer released nothing in that turn. Never an error: a
/// trip that cannot be recorded must not stop the files being restored.
pub(super) fn trip_for_undone_turn(home: &Path, agent: &str, turn: &str) -> Vec<String> {
    trip_with(home, agent, turn, |model, hitl_id| {
        // A stopped agent's log is ours to write while we hold its sentinel;
        // otherwise its runtime is the only writer.
        let dir = home.join("agents").join(agent);
        if let SentinelProbe::Free(_held) = probe_sentinel(&dir) {
            let identity = AgentIdentity::load(&dir)?;
            let version = crate::channel_writer::read_key_version(&dir);
            return ChannelDecisionStore::new(
                home.to_path_buf(),
                agent.into(),
                Arc::new(identity),
                version,
            )
            .trip_reviewer(model, "", BreakerTrigger::UserUndo, Some(hitl_id));
        }
        let p = json!({
            "model_id": model,
            "trigger": BreakerTrigger::UserUndo,
            "hitl_id": hitl_id,
        });
        dial_answer(home, agent, mur_common::hitl::HITL_REVIEWER_TRIP_METHOD, p).map(|_| ())
    })
}

fn trip_with(
    home: &Path,
    agent: &str,
    turn: &str,
    record: impl Fn(&str, &str) -> Result<()>,
) -> Vec<String> {
    let releases = match super::hitl_releases::released_in_turn(home, agent, turn) {
        Ok(r) => r,
        Err(e) => {
            return vec![format!(
                "warning: cannot tell whether the reviewer released anything in this turn, so it \
                 was not switched off: {e:#}"
            )];
        }
    };
    releases
        .into_iter()
        .map(|(model, hitl_id)| {
            match record(&model, &hitl_id) {
                Ok(()) => format!("the reviewer ({model}) is now off for '{agent}'"),
                // `hitl undo` records the trip even after its turn has ended.
                Err(e) => format!(
                    "warning: the reviewer ({model}) is STILL ON for '{agent}': {e:#}\n\
                     to switch it off, start the agent and run \
                     `mur agent hitl {agent} undo {hitl_id}`; it will say the turn has ended, \
                     and `mur agent hitl {agent} reviewer-status` then shows the breaker tripped"
                ),
            }
        })
        .collect()
}

pub fn cmd_reviewer_status(agent: &str) -> Result<()> {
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
    out += &format!(
        "undo:   up to {} bytes per release\n",
        cfg.checkpoint_cap_bytes()
    );
    let trips = match read_log(home, agent) {
        // The same reading every release check gives it.
        Err(e) => {
            out += &format!(
                "breaker: counts as TRIPPED; the reviewer is not called: the decision log \
                 cannot be read: {e:#}\n"
            );
            return Ok(out);
        }
        Ok(None) => Vec::new(),
        Ok(Some(log)) => signed(&log.channel_id, &log.events, &log.pubkey)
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

fn word_of(t: BreakerTrigger) -> String {
    serde_json::to_value(t)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "hitl_reviewer_tests.rs"]
mod tests;
