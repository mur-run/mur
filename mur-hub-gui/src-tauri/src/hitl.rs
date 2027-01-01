use mur_common::hitl::surface::HUB_SURFACE;
use mur_core::a2a_dial::{DialMode, dial_answer, dial_method};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[tauri::command]
pub fn agent_hitl_respond(
    name: String,
    hitl_id: String,
    allow: bool,
    reason: Option<String>,
    shown_hash: Option<String>,
) -> Result<(), String> {
    let shown = shown_hash.unwrap_or_default();
    respond(&name, &hitl_id, allow, reason, HUB_SURFACE, &shown)
}

/// Answer one in-chat tool gate. Shared by the card's buttons and the
/// session auto-allow in `chat.rs`, so both are signed the same way.
///
/// `shown` is the hash the card was built with (`session_allow::decorate`):
/// the runtime refuses an allow given for a call other than the waiting one.
///
/// `surface` is what the runtime records: `HUB_SURFACE` only when a person
/// pressed the button, `AUTO_SURFACE` for a session auto-allow. A
/// remembered decision is replayed only from a human surface (spec §7), so
/// labelling an auto-allow `hub` would let it replay for days.
pub fn respond(
    name: &str,
    hitl_id: &str,
    allow: bool,
    reason: Option<String>,
    surface: &str,
    shown: &str,
) -> Result<(), String> {
    let home = crate::mur_home_path();
    let mut payload = json!({
        "hitl_id": hitl_id,
        "allow": allow,
        "surface": surface,
        mur_common::hitl::shown::PARAM: shown,
    });
    if let Some(r) = reason {
        payload["reason"] = json!(r);
    }
    dial_answer(
        &home,
        name,
        mur_common::hitl::TOOL_HITL_RESPOND_METHOD,
        payload,
    )
    .map(|_| ())
    .map_err(|e| format!("{e:#}"))
}

/// One approval that was answered, on whatever surface.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnsweredView {
    pub hitl_id: String,
    pub allow: bool,
}

/// The latest answers agent `name` took. The runtime pushes nothing when an
/// approval is settled, so the chat asks while it shows an open card, to close
/// one that was answered in murmur, on the command line or in another window.
#[tauri::command]
pub async fn agent_hitl_answers(name: String) -> Result<Vec<AnsweredView>, String> {
    let home = crate::mur_home_path();
    tokio::task::spawn_blocking(move || {
        dial_method(
            &home,
            &name,
            mur_common::hitl::HITL_PENDING_METHOD,
            Value::Null,
            DialMode::RequireRunning,
        )
        .map(|v| answers(&v))
        .map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| format!("answers task panicked: {e}"))?
}

/// The answers in a `hitl/pending` reply. A runtime that predates them sends
/// none, and an entry that cannot be read says nothing about any card.
fn answers(reply: &Value) -> Vec<AnsweredView> {
    let listed = reply.get("answered").and_then(Value::as_array);
    listed
        .into_iter()
        .flatten()
        .filter_map(|a| AnsweredView::deserialize(a).ok())
        .collect()
}

/// Respond to a CHANNEL/workflow HITL gate (risk-tiered v3c gate) from the
/// Activity panel — appends a signed HitlResponse to the channel, the same
/// thing `mur channel approve` does on the CLI. Distinct from
/// `agent_hitl_respond`, which answers an agent's in-chat tool gate.
///
/// Off the main thread: a sync command runs on it, and reading and signing a
/// large channel log there freezes the window under the button just pressed.
#[tauri::command]
pub async fn channel_hitl_respond(
    channel_id: String,
    hitl_id: String,
    allow: bool,
    reason: Option<String>,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        // `approve` takes `deny`, so invert.
        mur_core::cmd::channel::approve_as(HUB_SURFACE, &channel_id, &hitl_id, !allow, reason)
            .map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| format!("respond task failed: {e}"))?
}

/// One unresolved HITL gate for the Home unified inbox.
#[derive(Debug, Clone, Serialize)]
pub struct HitlRequestView {
    pub channel_id: String,
    pub hitl_id: String,
    pub agent: String,
    /// See `PendingHitlGate`: the card must not offer Approve without it.
    pub action: Option<String>,
    pub note: Option<String>,
    pub risk: String,
    pub ts: String,
}

impl From<mur_core::cmd::channel::PendingHitlGate> for HitlRequestView {
    fn from(g: mur_core::cmd::channel::PendingHitlGate) -> Self {
        Self {
            channel_id: g.channel_id,
            hitl_id: g.hitl_id,
            agent: g.agent,
            action: g.action,
            note: g.note,
            risk: serde_json::to_value(g.risk)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "write".into()),
            ts: g.ts.to_rfc3339(),
        }
    }
}

/// The Home inbox's read of every channel.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PendingListView {
    pub items: Vec<HitlRequestView>,
    /// Channels that could not be read: `items` says nothing about them.
    pub unreadable_channels: Vec<String>,
}

/// Every unresolved HITL gate across all channels.
fn read_pending() -> Result<PendingListView, String> {
    mur_core::cmd::channel::pending_hitl_gates(&crate::mur_home_path())
        .map(|found| PendingListView {
            items: found.gates.into_iter().map(HitlRequestView::from).collect(),
            unreadable_channels: found.unreadable_channels,
        })
        .map_err(|e| {
            tracing::warn!("failed to list pending approvals: {e:#}");
            format!("{e:#}")
        })
}

/// [`read_pending`], fail-open: a read error yields an empty list (the
/// per-agent chat views remain the authoritative HITL surface; this is a
/// convenience rollup). For `panel_activities` (Activities tab).
pub fn pending_views() -> Vec<HitlRequestView> {
    read_pending().unwrap_or_default().items
}

/// List every unresolved HITL gate across all channels, for the Home unified
/// inbox. Off the main thread: it reads every channel log, and Home polls it.
/// A failed read is an error, not an empty list: Home then keeps the cards it
/// has instead of dropping approvals nobody answered. Channels that could not
/// be read are named, so Home can do the same for theirs.
#[tauri::command]
pub async fn hitl_pending_list() -> Result<PendingListView, String> {
    tokio::task::spawn_blocking(read_pending)
        .await
        .map_err(|e| format!("pending task failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_agent_runtime::hitl::parked::Parking;
    use mur_agent_runtime::protocol::a2a_server::{MethodHandler, RequestContext};
    use mur_agent_runtime::protocol::methods::hitl_pending::HitlPendingHandler;

    /// Read from what the runtime really sends, not from a copy of its shape.
    #[tokio::test]
    async fn answers_given_on_any_surface_are_read_from_the_runtimes_reply() {
        let parking = Parking::default();
        parking.note_answer("h1", true);
        parking.note_answer("h2", false);
        let reply = HitlPendingHandler::new(parking)
            .handle(None, &RequestContext::none())
            .await
            .unwrap();
        let got: Vec<_> = answers(&reply)
            .into_iter()
            .map(|a| (a.hitl_id, a.allow))
            .collect();
        assert_eq!(got, [("h1".to_string(), true), ("h2".to_string(), false)]);
    }

    #[test]
    fn a_reply_without_readable_answers_settles_nothing() {
        for reply in [
            json!({ "pending": [] }),
            json!({ "answered": [{ "hitl_id": "h1" }, "h2"] }),
            Value::Null,
        ] {
            assert_eq!(answers(&reply), []);
        }
    }
}
