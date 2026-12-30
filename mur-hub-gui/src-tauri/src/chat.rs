//! Two-way chat with an agent over A2A `message/send` (H1), with token streaming.
//!
//! When the agent is running we dial its socket and stream token deltas to the
//! frontend as `chat-delta` Tauri events as they generate; otherwise we fall
//! back to a one-shot ephemeral dial. Multi-turn context is threaded by passing
//! the previous turn's task id back as `context.task_id`.

use mur_channel::ChannelService;
use mur_common::channel::{ChannelActor, ChannelEvent, EventKind};
use mur_core::a2a_dial::{DialMode, dial_message_streaming, dial_method};
use mur_core::mobile::check_turn_channel;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager};

/// Maps an agent name to the task id of its current in-flight chat turn, so a
/// Stop action can cancel by an id the Hub already holds. Single source of
/// truth for the cancel path.
#[derive(Default)]
pub struct ChatRegistry(Mutex<HashMap<String, String>>);

impl ChatRegistry {
    pub fn set(&self, agent: &str, task_id: &str) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(agent.to_string(), task_id.to_string());
    }
    pub fn get(&self, agent: &str) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(agent)
            .cloned()
    }
    pub fn clear(&self, agent: &str) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(agent);
    }
}

/// Tauri-managed wrapper around [`ChatRegistry`].
#[derive(Default)]
pub struct ChatRegistryState(pub ChatRegistry);

#[derive(Serialize, Clone)]
pub struct ChatDelta {
    pub agent: String,
    pub text: String,
    /// True for the model's transient reasoning (shown as a "thinking"
    /// indicator), false for the user-facing answer.
    pub thinking: bool,
    /// The turn id the runtime stamps on each delta, so the UI can correlate a
    /// delta to its conversation (empty for agents predating per-connection
    /// routing).
    pub task_id: String,
}

#[derive(Serialize)]
pub struct ChatReply {
    /// The agent's full reply text.
    pub reply: String,
    /// The task id of this turn — pass it back as `context_task_id` next turn.
    pub task_id: String,
    /// Whether the reply was streamed token-by-token (vs a one-shot fallback).
    pub streamed: bool,
    /// Raw `Task.usage` JSON from the runtime (Task 6: `model_ref` +
    /// `route_reason`, among other fields), passed through verbatim so the Hub
    /// chat's decision caption (Task 8) can render without a re-hydrate.
    /// `None` for stub/misconfigured backends or older runtimes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    /// Set when the turn ended without a reply — stopped, failed, or an
    /// approval that timed out — with the runtime's cause. `reply` is empty
    /// then, and `task_id` is the ended turn's id only when the runtime
    /// remembered it (#2445), else empty so the caller keeps its thread.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
}

/// How a dialed turn finished, read from the final Task.
#[derive(Debug, PartialEq)]
enum Finished {
    /// Completed; the last agent message's text (may be empty).
    Reply(String),
    /// Cancelled or failed. `thread` is the task id to continue from, set
    /// only when the runtime says it remembered the turn (#2071): threading
    /// onto a key it never stored would start the conversation over.
    Ended {
        cause: String,
        thread: Option<String>,
    },
}

fn finished_turn(task: &Value) -> Finished {
    use mur_core::cmd::agent::cli::{remembered_task_id, task_outcome};
    if let Err(cause) = task_outcome(task) {
        return Finished::Ended {
            cause,
            thread: remembered_task_id(task),
        };
    }
    let reply = task
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|msgs| {
            msgs.iter()
                .rev()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("agent"))
        })
        .map(extract_text)
        .unwrap_or_default();
    Finished::Reply(reply)
}

/// Send `text` to agent `name` and return its reply, streaming token deltas as
/// `chat-delta` events while it generates.
#[tauri::command]
pub async fn agent_chat_send(
    app: AppHandle,
    registry: tauri::State<'_, ChatRegistryState>,
    name: String,
    text: String,
    task_id: String,
    context_task_id: Option<String>,
    // Channel picked in the chat window's rail; `None` = the agent's latest.
    channel_id: Option<String>,
) -> Result<ChatReply, String> {
    let home = crate::mur_home_path();
    check_turn_channel(&home, channel_id.as_deref()).map_err(|e| e.to_string())?;
    // Pin the turn to ONE channel up front: HITL session scope and persistence
    // must agree, and the "latest" fallback would otherwise leave HITL unscoped.
    let channel_id = resolve_turn_channel(&home, &name, channel_id);
    // Register the in-flight id synchronously so a Stop pressed mid-turn can
    // cancel by it. Cleared once the turn returns (below).
    registry.0.set(&name, &task_id);
    let name_clear = name.clone();

    // Capture what we need to persist the exchange AFTER a successful reply,
    // before `text`/`task_id`/`home`/`name` are moved into the dial below. We do
    // NOT persist the user turn up front: writing both turns together, only on
    // success, avoids orphaned user messages (on dial error / empty reply) and
    // duplicate user turns on retry, and pins both halves to one channel.
    let persist_home = home.clone();
    let persist_name = name.clone();
    let hitl_channel = channel_id.clone();
    let persist_channel = channel_id;
    let persist_user_text = text.clone();
    let user_task_id = task_id.clone();
    let chip_app = app.clone();
    let chip_agent = name.clone();

    let mut params = json!({
        "message": { "role": "user", "parts": [{ "kind": "text", "text": text }] },
        "task_id": task_id,
    });
    if let Some(parent) = continued(context_task_id, hitl_channel.as_deref()) {
        params["context"] = json!({ "task_id": parent });
    }

    let dialed = tokio::task::spawn_blocking(move || {
        let agent = name.clone();
        let app2 = app.clone();
        let app3 = app.clone();
        let app4 = app.clone();
        let app5 = app.clone();
        let mut ssh_steps = std::collections::HashSet::new();
        let mut browser_steps = std::collections::HashSet::new();
        // Stream over the running agent's socket; fall back to a one-shot
        // ephemeral dial if it isn't running.
        match dial_message_streaming(
            &home,
            &name,
            params.clone(),
            |delta, thinking, task_id| {
                let _ = app.emit(
                    "chat-delta",
                    ChatDelta {
                        agent: agent.clone(),
                        text: delta.to_string(),
                        thinking,
                        task_id: task_id.to_string(),
                    },
                );
            },
            |hitl_params| on_hitl(&app2, &name, hitl_channel.as_deref(), &hitl_params),
            |step| {
                app3.state::<crate::session_allow::TerminalsState>()
                    .on_step(&name, &step);
                if let Some(chip) = crate::proposal_chip::chip_from_step(&agent, &step) {
                    let _ = app3.emit(crate::proposal_chip::PROPOSAL_EVENT, chip);
                }
                if crate::tool_step::is_tool_done(
                    &mut ssh_steps,
                    &step,
                    mur_agent_runtime::tools::ssh_request::SSH_REQUEST,
                ) {
                    let _ = app4.emit(crate::ssh_admin::SSH_REQUEST_EVENT, agent.clone());
                }
                if crate::tool_step::is_tool_done(
                    &mut browser_steps,
                    &step,
                    mur_agent_runtime::tools::browser_request::BROWSER_REQUEST,
                ) {
                    let _ = app4.emit(crate::browser_admin::BROWSER_REQUEST_EVENT, agent.clone());
                }
            },
        ) {
            Ok(v) => Ok((v, true)),
            Err(e) if e.to_string().contains("is not running") => {
                // No steps stream on a one-shot dial: compare the agent's
                // open SSH requests around the turn instead.
                let before = crate::ssh_admin::pending_stamp(&home, &name);
                let web_before = crate::browser_admin::pending_stamp(&home, &name);
                let r = dial_method(&home, &name, "message/send", params, DialMode::Auto)
                    .map(|v| (v, false));
                if crate::ssh_admin::pending_stamp(&home, &name) != before {
                    let _ = app5.emit(crate::ssh_admin::SSH_REQUEST_EVENT, agent.clone());
                }
                if crate::browser_admin::pending_stamp(&home, &name) != web_before {
                    let _ = app5.emit(crate::browser_admin::BROWSER_REQUEST_EVENT, agent.clone());
                }
                r
            }
            Err(e) => Err(e),
        }
    })
    .await
    .map_err(|e| format!("chat task panicked: {e}"))?;

    // The turn is over (success or failure) — clear the in-flight id so a late
    // Stop doesn't cancel an unrelated future turn.
    registry.0.clear(&name_clear);

    let (task, streamed) = dialed.map_err(|e| e.to_string())?;
    let task_id = task
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let reply = match finished_turn(&task) {
        Finished::Reply(r) => r,
        // #2445: a stopped or failed turn writes nothing to the channel, but
        // the runtime kept its ledger under its own id — hand that id back so
        // the next send threads onto it instead of the last good turn.
        Finished::Ended { cause, thread } => {
            return Ok(ChatReply {
                reply: String::new(),
                task_id: thread.unwrap_or_default(),
                streamed,
                usage: task.get("usage").cloned(),
                ended: Some(cause),
            });
        }
    };
    if reply.is_empty() {
        return Err("the agent returned no reply".into());
    }
    // A chip the runtime attached to the reply (an MCP edit only a restart
    // applies) — same event as a streamed `propose`.
    if let Some(chip) = crate::proposal_chip::chip_from_task(&chip_agent, &task) {
        let _ = chip_app.emit(crate::proposal_chip::PROPOSAL_EVENT, chip);
    }
    // Task 6: the runtime attaches `model_ref`/`route_reason` (plus token
    // counts) to `Task.usage`. Pass it through verbatim — both back to the
    // caller (so the just-sent bubble can render the caption immediately) and
    // into the persisted channel event (so it survives a reload).
    let usage = task.get("usage").cloned();
    // Persist the whole exchange atomically into ONE channel (best-effort).
    // `task_id` here is the response task id; the user turn keeps its request id.
    persist_exchange(
        &persist_home,
        &persist_name,
        persist_channel.as_deref(),
        &persist_user_text,
        Some(&user_task_id),
        &reply,
        Some(&task_id),
        usage.clone(),
    );
    Ok(ChatReply {
        reply,
        task_id,
        streamed,
        usage,
        ended: None,
    })
}

/// What a turn continues: the turn before it, else its channel. A chat that was
/// just opened or reloaded knows no earlier turn, and what a person refused in
/// that channel must still count.
fn continued(turn: Option<String>, channel: Option<&str>) -> Option<String> {
    turn.or_else(|| channel.map(str::to_owned))
}

/// Route one `tool/approval_needed` batch: auto-allow it when every call is
/// covered by a session answer in this `(agent, channel)` scope, else hand it
/// to the chat. Either way the chat gets the event, so an auto-allow is shown,
/// never silent.
fn on_hitl(app: &AppHandle, agent: &str, channel: Option<&str>, params: &Value) {
    use crate::session_allow::{Plan, SessionAllowState, TerminalsState, event_payload, plan};
    let store = app.state::<SessionAllowState>();
    let terminals = app.state::<TerminalsState>().seen(agent);
    match plan(&store.0, agent, channel, params) {
        Plan::AutoAllow(calls) => {
            let _ = app.emit(
                "hitl-approval-needed",
                event_payload(agent, channel, params, &calls, &terminals, true),
            );
            for c in calls {
                let key = c.grant.map(|(k, _)| k).unwrap_or_default();
                tracing::info!(
                    agent,
                    channel = channel.unwrap_or(""),
                    key = %key,
                    hitl_id = %c.hitl_id,
                    "HITL auto-allowed by a session answer"
                );
                // Off the streaming thread: its socket must keep being read
                // while the answer goes out on a connection of its own.
                let agent = agent.to_string();
                std::thread::spawn(move || {
                    if let Err(e) = crate::hitl::respond(
                        &agent,
                        &c.hitl_id,
                        true,
                        None,
                        mur_common::hitl::surface::AUTO_SURFACE,
                        &c.shown,
                    ) {
                        tracing::warn!(error = %e, hitl_id = %c.hitl_id, "session auto-allow failed");
                    }
                });
            }
        }
        Plan::Ask(calls) => {
            let _ = app.emit(
                "hitl-approval-needed",
                event_payload(agent, channel, params, &calls, &terminals, false),
            );
        }
    }
}

/// Cancel agent `name`'s in-flight chat turn by dialing `tasks/cancel` with the
/// id the Hub stored when the send began. No-ops if nothing is in flight; a
/// benign "already finished / not running" error is swallowed (the turn is over).
#[tauri::command]
pub async fn agent_chat_cancel(
    registry: tauri::State<'_, ChatRegistryState>,
    name: String,
) -> Result<(), String> {
    let Some(task_id) = registry.0.get(&name) else {
        return Ok(()); // nothing in flight — nothing to cancel
    };
    let home = crate::mur_home_path();
    let params = json!({ "id": task_id });
    tokio::task::spawn_blocking(move || {
        // Separate connection so it doesn't fight the in-progress streaming read.
        match dial_method(
            &home,
            &name,
            "tasks/cancel",
            params,
            DialMode::RequireRunning,
        ) {
            Ok(_) => Ok(()),
            // The turn may have just finished, or the agent stopped — benign for
            // a cancel. Surface only genuine/unexpected failures.
            Err(e)
                if {
                    let s = e.to_string();
                    s.contains("not cancellable")
                        || s.contains("not found")
                        || s.contains("is not running")
                } =>
            {
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        }
    })
    .await
    .map_err(|e| format!("cancel task panicked: {e}"))?
}

/// Concatenate the text parts of an A2A message.
fn extract_text(message: &Value) -> String {
    message
        .get("parts")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

// ─── Channel persistence ───────────────────────────────────────────────────

/// The channel a turn belongs to: the rail's explicit pick, else the agent's
/// latest channel, else a fresh one created now — so even an agent's first turn
/// has a session scope and is offered "don't ask again this session". Creating
/// up front writes no messages: a failed turn leaves an empty channel, which the
/// next turn reuses as the latest. `None` only if the channel store itself fails
/// (that turn then asks for every HITL as usual).
fn resolve_turn_channel(
    home: &std::path::Path,
    agent: &str,
    explicit: Option<String>,
) -> Option<String> {
    if explicit.is_some() {
        return explicit;
    }
    let resolved =
        ChannelService::open(home).and_then(|svc| match svc.latest_for_agent(agent)? {
            Some(id) => Ok(id),
            None => Ok(svc
                .create_for_agent(agent, mur_channel::service::ChannelOwner::Legacy)?
                .id),
        });
    match resolved {
        Ok(id) => Some(id),
        Err(e) => {
            tracing::warn!("turn channel resolution failed for {agent}: {e:#}");
            None
        }
    }
}

/// Persist one user→agent exchange into the agent's channel — the explicit
/// `channel_id` when the chat window's rail picked one, else the agent's latest —
/// resolving the channel ONCE so both halves land together (never split across
/// channels if a newer channel appears mid-turn). Best-effort: failures are logged, never
/// surfaced to the chat. The channel is created here on the first real exchange,
/// so a failed/empty turn writes nothing (no orphaned user message).
#[allow(clippy::too_many_arguments)]
fn persist_exchange(
    home: &std::path::Path,
    agent: &str,
    channel_id: Option<&str>,
    user_text: &str,
    user_task_id: Option<&str>,
    agent_text: &str,
    agent_task_id: Option<&str>,
    agent_usage: Option<Value>,
) {
    let res = (|| -> anyhow::Result<()> {
        check_turn_channel(home, channel_id)?;
        let svc = ChannelService::open(home)?;
        let id = match channel_id {
            Some(id) => id.to_string(),
            None => match svc.latest_for_agent(agent)? {
                Some(id) => id,
                None => {
                    svc.create_for_agent(agent, mur_channel::service::ChannelOwner::Legacy)?
                        .id
                }
            },
        };
        svc.append_message(
            &id,
            ChannelActor::local_human(),
            EventKind::Message,
            user_text,
            user_task_id,
        )?;
        // Build the agent payload by hand (rather than `append_message`) so we
        // can attach the turn's usage (Task 6: `model_ref`/`route_reason`) when
        // present — the Hub chat decision caption (Task 8) reads it back on
        // reload via `channel_load`.
        let mut agent_payload = serde_json::json!({ "text": agent_text });
        if let Some(t) = agent_task_id {
            agent_payload["task_id"] = serde_json::Value::String(t.to_string());
        }
        if let Some(u) = agent_usage {
            // At the payload's top level too: that is where every reader of
            // the log looks for a declined turn.
            if mur_common::channel::is_marked_declined(&u) {
                agent_payload[mur_common::channel::DECLINED_KEY] = true.into();
            }
            agent_payload["usage"] = u;
        }
        svc.append(
            &id,
            ChannelActor::Agent {
                id: agent.to_string(),
            },
            EventKind::Message,
            agent_payload,
            None,
        )?;
        Ok(())
    })();
    if let Err(e) = res {
        tracing::warn!("channel persist failed for {agent}: {e:#}");
    }
}

/// Events for hydration: the explicit `channel_id` when given, else the agent's
/// latest channel (empty when the agent has none yet).
fn load_channel_events(
    home: &std::path::Path,
    name: &str,
    channel_id: Option<&str>,
) -> anyhow::Result<Vec<ChannelEvent>> {
    let svc = ChannelService::open(home)?;
    let id = match channel_id {
        Some(id) => id.to_string(),
        None => match svc.latest_for_agent(name)? {
            Some(id) => id,
            None => return Ok(vec![]),
        },
    };
    svc.load_events(&id)
}

/// Tauri command: load channel events for hydration (see `load_channel_events`).
#[tauri::command]
pub async fn channel_load(
    name: String,
    channel_id: Option<String>,
) -> Result<Vec<ChannelEvent>, String> {
    let home = crate::mur_home_path();
    load_channel_events(&home, &name, channel_id.as_deref()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #2445: a stopped or failed turn the runtime remembered must hand its
    /// id back, so the next send threads onto it and sees its ledger.
    #[test]
    fn ended_turn_threads_only_when_remembered() {
        let cancelled = json!({
            "id": "task-stop", "state": "cancelled",
            "messages": [{ "role": "user", "parts": [{ "kind": "text", "text": "go" }] }],
            "usage": { "remembered": true }
        });
        assert_eq!(
            finished_turn(&cancelled),
            Finished::Ended {
                cause: "agent task cancelled".into(),
                thread: Some("task-stop".into())
            }
        );
        let failed = json!({
            "id": "task-f", "state": "failed",
            "error": { "message": "tool call denied: timed out" },
            "messages": [], "usage": { "remembered": true }
        });
        assert_eq!(
            finished_turn(&failed),
            Finished::Ended {
                cause: "tool call denied: timed out".into(),
                thread: Some("task-f".into())
            }
        );
        // An older runtime never stored it: threading there would blank history.
        let old = json!({ "id": "task-o", "state": "cancelled", "messages": [] });
        assert_eq!(
            finished_turn(&old),
            Finished::Ended {
                cause: "agent task cancelled".into(),
                thread: None
            }
        );
    }

    #[test]
    fn a_turn_without_an_earlier_one_continues_its_channel() {
        let turn = || Some("t1".to_owned());
        assert_eq!(continued(turn(), Some("ch")), turn());
        assert_eq!(continued(None, Some("ch")).as_deref(), Some("ch"));
        assert_eq!(continued(None, None), None);
    }

    #[test]
    fn completed_turn_is_a_reply() {
        let done = json!({
            "id": "task-ok", "state": "completed",
            "messages": [{ "role": "agent", "parts": [{ "kind": "text", "text": "hi" }] }]
        });
        assert_eq!(finished_turn(&done), Finished::Reply("hi".into()));
        let empty = json!({ "id": "task-e", "state": "completed", "messages": [] });
        assert_eq!(finished_turn(&empty), Finished::Reply(String::new()));
    }

    #[test]
    fn registry_set_get_clear() {
        let reg = ChatRegistry::default();
        assert_eq!(reg.get("alice"), None);
        reg.set("alice", "task-1");
        assert_eq!(reg.get("alice").as_deref(), Some("task-1"));
        reg.clear("alice");
        assert_eq!(reg.get("alice"), None);
    }

    #[test]
    fn cancel_lookup_is_none_when_absent() {
        let reg = ChatRegistry::default();
        // No id registered for "ghost" → cancel must no-op (None lookup).
        assert_eq!(reg.get("ghost"), None);
    }
}

#[cfg(test)]
mod channel_tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn persist_exchange_writes_both_turns_to_one_channel() {
        let tmp = TempDir::new().unwrap();
        persist_exchange(
            tmp.path(),
            "qa",
            None,
            "the question",
            Some("u-1"),
            "the answer",
            Some("a-1"),
            Some(serde_json::json!({"model_ref": "haiku", "route_reason": "smart-background"})),
        );
        let svc = ChannelService::open(tmp.path()).unwrap();
        let id = svc.latest_for_agent("qa").unwrap().expect("channel");
        let evs = svc.load_events(&id).unwrap();
        // Both halves landed in the same channel, in order.
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].payload["text"], "the question");
        assert_eq!(evs[1].payload["text"], "the answer");
        // Usage (Task 6/8: model_ref + route_reason) rides along on the agent
        // half only — the caption reads it back via `channel_load`.
        assert_eq!(evs[1].payload["usage"]["model_ref"], "haiku");
        assert_eq!(evs[1].payload["usage"]["route_reason"], "smart-background");
        assert!(evs[0].payload.get("usage").is_none());
        // A second exchange appends to the SAME channel, not a new one.
        persist_exchange(tmp.path(), "qa", None, "q2", None, "a2", None, None);
        assert_eq!(svc.list(10).unwrap().len(), 1);
        assert_eq!(svc.load_events(&id).unwrap().len(), 4);
    }

    #[test]
    fn a_declined_exchange_is_marked_in_the_channel() {
        let tmp = TempDir::new().unwrap();
        let declined = Some(serde_json::json!({ mur_common::channel::DECLINED_KEY: true }));
        let plain = Some(serde_json::json!({ "model_ref": "haiku" }));
        persist_exchange(tmp.path(), "qa", None, "q", None, "half", None, declined);
        persist_exchange(tmp.path(), "qa", None, "q2", None, "a2", None, plain);
        let svc = ChannelService::open(tmp.path()).unwrap();
        let id = svc.latest_for_agent("qa").unwrap().expect("channel");
        let marked: Vec<bool> = svc
            .load_events(&id)
            .unwrap()
            .iter()
            .map(|e| mur_common::channel::is_declined_reply(&e.payload))
            .collect();
        assert_eq!(marked, [false, true, false, false]);
    }

    #[test]
    fn explicit_channel_id_wins_over_latest() {
        let tmp = TempDir::new().unwrap();
        let svc = ChannelService::open(tmp.path()).unwrap();
        let old = svc
            .create_for_agent("qa", mur_channel::service::ChannelOwner::Legacy)
            .unwrap()
            .id;
        svc.append_message(
            &old,
            ChannelActor::local_human(),
            EventKind::Message,
            "old q",
            None,
        )
        .unwrap();
        let new = svc
            .create_for_agent("qa", mur_channel::service::ChannelOwner::Legacy)
            .unwrap()
            .id;
        svc.append_message(
            &new,
            ChannelActor::local_human(),
            EventKind::Message,
            "new q",
            None,
        )
        .unwrap();
        assert_eq!(
            svc.latest_for_agent("qa").unwrap().as_deref(),
            Some(new.as_str())
        );

        // Hydration: no id → latest; explicit id → that channel, even if older.
        let latest = load_channel_events(tmp.path(), "qa", None).unwrap();
        assert_eq!(latest[0].payload["text"], "new q");
        let picked = load_channel_events(tmp.path(), "qa", Some(&old)).unwrap();
        assert_eq!(picked[0].payload["text"], "old q");

        // Persistence follows the same choice: the turn lands in the picked channel.
        persist_exchange(tmp.path(), "qa", Some(&old), "q2", None, "a2", None, None);
        assert_eq!(svc.load_events(&old).unwrap().len(), 3);
        assert_eq!(svc.load_events(&new).unwrap().len(), 1);
    }

    /// #3196: the Hub writes the exchange itself, so it must refuse a log.
    #[test]
    fn an_agent_log_is_refused_and_never_written_to() {
        use mur_common::agent::{HITL_CHANNEL_FILE, START_CHANNEL_FILE};
        for marker in [HITL_CHANNEL_FILE, START_CHANNEL_FILE] {
            let tmp = TempDir::new().unwrap();
            let svc = ChannelService::open(tmp.path()).unwrap();
            let log = svc
                .create_for_agent("qa", mur_channel::service::ChannelOwner::Legacy)
                .unwrap()
                .id;
            assert!(check_turn_channel(tmp.path(), Some(&log)).is_ok());
            let dir = tmp.path().join("agents").join("qa");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(marker), &log).unwrap();
            assert!(check_turn_channel(tmp.path(), Some(&log)).is_err());
            persist_exchange(tmp.path(), "qa", Some(&log), "q", None, "a", None, None);
            assert!(svc.load_events(&log).unwrap().is_empty(), "{marker}");
        }
    }

    #[test]
    fn turn_channel_creates_first_then_reuses_latest() {
        let tmp = TempDir::new().unwrap();
        let svc = ChannelService::open(tmp.path()).unwrap();
        // No channel yet: one is created so the first turn has a scope…
        let first = resolve_turn_channel(tmp.path(), "qa", None).expect("created");
        assert_eq!(svc.list(10).unwrap().len(), 1);
        // …it holds no messages until a reply succeeds…
        assert!(svc.load_events(&first).unwrap().is_empty());
        // …and the next turn reuses it rather than creating another.
        assert_eq!(resolve_turn_channel(tmp.path(), "qa", None), Some(first));
        assert_eq!(svc.list(10).unwrap().len(), 1);

        let old = svc
            .create_for_agent("qa", mur_channel::service::ChannelOwner::Legacy)
            .unwrap()
            .id;
        let new = svc
            .create_for_agent("qa", mur_channel::service::ChannelOwner::Legacy)
            .unwrap()
            .id;
        // Explicit pick wins; otherwise the latest.
        assert_eq!(
            resolve_turn_channel(tmp.path(), "qa", Some(old.clone())),
            Some(old.clone())
        );
        assert_eq!(
            resolve_turn_channel(tmp.path(), "qa", None),
            Some(new.clone())
        );
        // Another agent's channels never leak in: it gets its own.
        let other = resolve_turn_channel(tmp.path(), "other", None).unwrap();
        assert!(other != old && other != new);
    }
}
