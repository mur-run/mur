//! Closing an approval card that was answered in another window.
//!
//! An ssh-agent sign request belongs to no turn, so the runtime shows it on
//! every connection with a turn running and the first answer settles it. The
//! other windows have to find out themselves: a card can outlive the turn's
//! connection it arrived on, so nothing the runtime pushes would reach them
//! all. Each window therefore asks `hitl/pending` about its own card until
//! the card is settled or its countdown is over.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use mur_agent_runtime::hitl::ssh::SSH_SIGN_TOOL;
use serde_json::Value;
use tokio::sync::mpsc;

use super::app::App;
use super::stream::{HitlRequest, StreamMsg};
use crate::a2a_dial::{DialMode, dial_method};

/// How often an open card is checked: about how long a card answered in
/// another window stays on this one.
const CHECK_EVERY: Duration = Duration::from_millis(500);

/// How long decision keys are ignored after a card closed by itself.
const SWAP_GUARD: Duration = Duration::from_millis(800);

/// Whether `tool`'s prompt is shown in every window rather than only in the
/// one whose turn asked.
pub(super) fn is_shared(tool: &str) -> bool {
    tool == SSH_SIGN_TOOL
}

/// Watch a shared card on a thread of its own; any other card is left alone
/// (`hitl/pending` does not list a call its own window can still answer).
/// Detached like the turn's dial, so it never holds up quitting.
pub(super) fn watch(home: PathBuf, agent: String, req: &HitlRequest, tx: mpsc::Sender<StreamMsg>) {
    if !is_shared(&req.tool_name) {
        return;
    }
    let (id, until) = (req.hitl_id.clone(), req.retire_at());
    std::thread::spawn(move || {
        while Instant::now() < until && !tx.is_closed() {
            std::thread::sleep(CHECK_EVERY);
            // A failed dial says nothing about the card: ask again.
            let Ok(v) = dial_method(
                &home,
                &agent,
                mur_common::hitl::HITL_PENDING_METHOD,
                Value::Null,
                DialMode::RequireRunning,
            ) else {
                continue;
            };
            if let Some(allow) = settled(&v, &id) {
                let _ = tx.blocking_send(StreamMsg::HitlElsewhere { hitl_id: id, allow });
                return;
            }
        }
    });
}

/// Read a `hitl/pending` answer. `None` = `id` still waits. `Some(None)` = it
/// no longer does, but how it ended is not known (the agent restarted, or its
/// runtime predates `answered`).
fn settled(v: &Value, id: &str) -> Option<Option<bool>> {
    let find = |key: &str| {
        v.get(key)?
            .as_array()?
            .iter()
            .find(|c| c.get("hitl_id").and_then(Value::as_str) == Some(id))
    };
    // No list at all is not an answer about this card.
    v.get("pending")?.as_array()?;
    if find("pending").is_some() {
        return None;
    }
    Some(find("answered").and_then(|a| a.get("allow")?.as_bool()))
}

/// Take the card for `hitl_id` off this window, then say why. A card this
/// window already answered is gone, so nothing is said about it.
pub(super) fn close(app: &mut App, hitl_id: &str, allow: Option<bool>) {
    let tool = if let Some(req) = app.hitl.take_if(|r| r.hitl_id == hitl_id) {
        let now = Instant::now();
        app.hitl_resolved_at = Some(now);
        app.hitl_swapped_at = Some(now);
        app.hitl_selected = 0;
        if let Some(sid) = &req.step_id {
            app.clear_card_awaiting(sid);
        }
        req.tool_name
    } else if let Some(i) = app
        .hitl_queue
        .iter()
        .position(|(_, r)| r.hitl_id == hitl_id)
    {
        match app.hitl_queue.remove(i) {
            Some((_, req)) => req.tool_name,
            None => return,
        }
    } else {
        return;
    };
    app.push_system(note(&tool, allow));
    app.needs_full_redraw = true;
}

/// The line left where the card was.
pub(super) fn note(tool: &str, allow: Option<bool>) -> String {
    match allow {
        Some(true) => format!("`{tool}` 已在其他 SESSION 同意 — approved in another session"),
        Some(false) => format!("`{tool}` 已在其他 SESSION 拒絕 — denied in another session"),
        None => format!(
            "`{tool}` 已不再等待授權 — no longer waiting: answered in another session, \
             or the agent restarted"
        ),
    }
}

/// A card closed under the user's fingers: the key meant for it must not
/// answer the next card, pick a suggested reply or send the composer.
pub(super) fn swallows(app: &App, key: &crossterm::event::KeyEvent) -> bool {
    use crossterm::event::{KeyCode, KeyModifiers};
    app.hitl_swapped_at
        .is_some_and(|t| t.elapsed() < SWAP_GUARD)
        && !key.modifiers.contains(KeyModifiers::CONTROL)
        && match key.code {
            KeyCode::Enter | KeyCode::Esc => true,
            KeyCode::Char('y' | 'Y' | 'n' | 'N' | '1'..='4') => app.input_text().is_empty(),
            _ => false,
        }
}

#[cfg(test)]
#[path = "hitl_elsewhere_tests.rs"]
mod tests;
