//! #2712 follow-up: answer a background turn's parked approval from murmur.
//!
//! `/approve [id]` and `/deny [id]` answer a call the runtime is holding for a
//! human (`hitl/pending`). They go through the same `tool/hitl_respond`, with
//! the home's approval token, that the modal and `mur agent hitl approve` use,
//! so the runtime's approval authority is still the only thing deciding
//! whether an allow is a human's.
//!
//! Which call: a given id prefix is matched against every parked call of this
//! agent. Without one, the call waiting in the channel in front is answered —
//! but only when it is the only one there. Two or more are listed, never
//! guessed between: an approval is not something to answer by elimination.

use std::path::PathBuf;

use tokio::sync::mpsc;

use super::app::App;
use super::bg_turn::{Parked, ParkedCall, WAITING_MARKER, fetch_parked};
use super::recover::{HitlFailure, classify_hitl_failure, is_conversation_busy};
use super::stream::{StreamMsg, hitl_respond_params};
use crate::a2a_dial::{DialMode, dial_method};
use crate::cmd::agent::hitl_pending::{indented, may_allow, shown, unique_prefix_len};

/// Recorded as the answering surface: a person typed the command.
const SURFACE: &str = mur_common::hitl::surface::CLI_SURFACE;

/// Which parked call a `/approve` or `/deny` means.
#[derive(Debug, PartialEq)]
pub(super) enum Pick<'a> {
    One(&'a ParkedCall),
    /// Nothing to answer; the message says why.
    None(String),
    /// Several candidates; the caller lists them.
    Many(Vec<&'a ParkedCall>),
}

/// Resolve `id` (an optional prefix) against `parked`, defaulting to the
/// channel in front.
pub(super) fn pick<'a>(parked: &'a Parked, id: Option<&str>, channel: Option<&str>) -> Pick<'a> {
    match id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => {
            let hits: Vec<_> = parked
                .calls
                .iter()
                .filter(|c| c.hitl_id.starts_with(p))
                .collect();
            match hits.len() {
                0 => Pick::None(format!(
                    "nothing waiting matches '{p}' — it may have been answered, timed out, \
                     or its turn ended"
                )),
                1 => Pick::One(hits[0]),
                _ => Pick::Many(hits),
            }
        }
        None => {
            let here: Vec<_> = match channel {
                Some(ch) => parked.in_channel(ch).collect(),
                None => Vec::new(),
            };
            match here.len() {
                0 if parked.calls.is_empty() => {
                    Pick::None("nothing is waiting for approval".into())
                }
                // Waiting elsewhere: name them, so the id is one copy away.
                0 => Pick::Many(parked.calls.iter().collect()),
                1 => Pick::One(here[0]),
                _ => Pick::Many(here),
            }
        }
    }
}

/// The id prefix every surface shows: wide enough to tell all parked calls
/// apart, never shorter than the CLI table's.
pub(super) fn short_ids(parked: &Parked) -> usize {
    let ids: Vec<&str> = parked.calls.iter().map(|c| c.hitl_id.as_str()).collect();
    unique_prefix_len(&ids)
}

pub(super) fn short(id: &str, width: usize) -> &str {
    &id[..id.len().min(width)]
}

fn what(c: &ParkedCall) -> &str {
    if c.label.is_empty() {
        &c.tool_name
    } else {
        &c.label
    }
}

/// One line per call: what it is and the two commands that answer it.
pub(super) fn answer_lines<'a>(
    calls: impl Iterator<Item = &'a ParkedCall>,
    width: usize,
) -> Vec<String> {
    calls
        .map(|c| {
            let id = short(&c.hitl_id, width);
            let line = format!(
                "  {WAITING_MARKER} {} — /approve {id}   (or /deny {id})",
                what(c)
            );
            match shown(&c.label, c.detail.as_deref()) {
                Some(d) => format!("{line}\n{}", indented(&d)),
                None => line,
            }
        })
        .collect()
}

/// A turn was refused as busy: ask, off the UI thread, whether the
/// conversation is held up by an approval. The runtime's refusal does not say,
/// on purpose: any caller can read it, while `hitl/pending` is the owner's.
pub(super) fn explain_busy(app: &App, refusal: &str, tx: &mpsc::Sender<StreamMsg>) {
    if !is_conversation_busy(refusal) {
        return;
    }
    let Some(channel_id) = app.channel.as_ref().map(|c| c.id.clone()) else {
        return;
    };
    let (home, agent, tx) = (app.home.clone(), app.agent.clone(), tx.clone());
    // Detached, like `spawn_stream`: a slow dial must not hold up quitting.
    std::thread::spawn(move || {
        let parked = fetch_parked(&home, &agent);
        let _ = tx.blocking_send(StreamMsg::BusyParked { channel_id, parked });
    });
}

/// Name the approvals holding up `channel_id`, if it is still in front.
/// Nothing parked there says nothing: the refusal is already on screen.
pub(super) fn on_busy_parked(app: &mut App, parked: &Parked, channel_id: &str) {
    if app.channel.as_ref().is_none_or(|c| c.id != channel_id) {
        return;
    }
    let lines = answer_lines(parked.in_channel(channel_id), short_ids(parked));
    if lines.is_empty() {
        return;
    }
    app.push_system(format!(
        "this conversation is waiting for your approval — answer it, then send again:\n{}",
        lines.join("\n")
    ));
}

/// `/approve [id]` (`allow`) or `/deny [id]`.
pub(super) async fn dispatch(app: &mut App, id: Option<String>, allow: bool) {
    let (h, a) = (app.home.clone(), app.agent.clone());
    let parked = tokio::task::spawn_blocking(move || fetch_parked(&h, &a))
        .await
        .unwrap_or_default();
    let channel = app.channel.as_ref().map(|c| c.id.clone());
    let call = match pick(&parked, id.as_deref(), channel.as_deref()) {
        Pick::One(c) => c.clone(),
        Pick::None(msg) => return app.push_system(msg),
        Pick::Many(calls) => {
            let width = short_ids(&parked);
            let verb = if allow { "approve" } else { "deny" };
            return app.push_system(format!(
                "more than one call is waiting — say which to {verb}:\n{}",
                answer_lines(calls.into_iter(), width).join("\n")
            ));
        }
    };
    let detail = shown(&call.label, call.detail.as_deref());
    if let (true, Some(d)) = (allow, &detail) {
        if let Err(why) = may_allow(d) {
            return app.push_system(format!("not approved — {why}\n{}", indented(d)));
        }
        // Without an id, the person may not have seen which call this is.
        if id.as_deref().is_none_or(|i| i.trim().is_empty()) {
            let width = short_ids(&parked);
            return app.push_system(format!(
                "read this first, then answer with its id:\n{}",
                answer_lines(std::iter::once(&call), width).join("\n")
            ));
        }
    }
    let said = detail
        .map(|d| format!("\n{}", indented(&d)))
        .unwrap_or_default();
    let (h, a, hid) = (app.home.clone(), app.agent.clone(), call.hitl_id.clone());
    let sent = tokio::task::spawn_blocking(move || respond(h, a, hid, allow)).await;
    let result = match sent {
        Ok(r) => r,
        Err(e) => Err(e.to_string()),
    };
    match result {
        Ok(()) if allow => app.push_system(format!("approved — {}{said}", what(&call))),
        Ok(()) => app.push_denied(format!("denied — {}{said}", what(&call))),
        Err(e) => app.push_system(failure_note(&call, &e)),
    }
}

fn respond(home: PathBuf, agent: String, hitl_id: String, allow: bool) -> Result<(), String> {
    dial_method(
        &home,
        &agent,
        "tool/hitl_respond",
        hitl_respond_params(&home, &hitl_id, allow, SURFACE),
        DialMode::RequireRunning,
    )
    .map(|_| ())
    .map_err(|e| format!("{e:#}"))
}

/// A failed answer is never reported as a decision that landed.
pub(super) fn failure_note(call: &ParkedCall, err: &str) -> String {
    match classify_hitl_failure(err) {
        HitlFailure::Expired => format!(
            "`{}` is no longer waiting — it was answered elsewhere, timed out, or its turn ended",
            what(call)
        ),
        HitlFailure::Answered(first) => super::hitl_elsewhere::note(what(call), first),
        HitlFailure::AgentGone => format!(
            "could not answer `{}`: the agent is not running, so its turn and the call died with it",
            what(call)
        ),
        HitlFailure::Other => format!("could not answer `{}`: {err}", what(call)),
    }
}

#[cfg(test)]
#[path = "bg_approve_tests.rs"]
mod tests;
