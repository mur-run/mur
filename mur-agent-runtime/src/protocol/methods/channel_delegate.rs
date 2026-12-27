//! `channel/delegate` (v3d-2): a delegated specialist runs the sub-goal and
//! appends its OWN reply, signed by its own identity, attributed to Agent{self}.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use mur_channel::ChannelService;
use mur_common::a2a::{Message, MessagePart};
use mur_common::channel::{ChannelActor, EventKind};
use mur_common::identity::AgentIdentity;
use serde_json::Value;

use crate::llm::RequestIntent;
use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};
use crate::task_runner::{TaskOutcome, TaskRunner, TaskSpec};

/// Derive the active fleet for a delegated turn from the (caller-supplied)
/// `channel_id`, **verified against the local fleet record**.
///
/// The channel id arrives in untrusted JSON-RPC params, so a string match on
/// `fleet-<name>` is not enough: a peer could dial with `channel_id="fleet-X"`
/// to make a non-member surface fleet-X-scoped skills (a confused deputy).
/// We therefore stamp `active_fleet` only when this agent is actually a member
/// (or the router) of an existing local fleet `<name>` — making `active_fleet`
/// a verified-local fact, like `active_project` (the cwd repo root). Any miss
/// (non-fleet channel, no such fleet on disk, not a member) yields `None`
/// (fail-closed), so fleet-scoped skills stay hidden outside their fleet.
fn verified_active_fleet(mur_home: &Path, agent: &str, channel_id: &str) -> Option<String> {
    let name = mur_common::fleet::fleet_name_from_channel_id(channel_id)?;
    let path = mur_home.join("fleets").join(name).join("fleet.yaml");
    let raw = std::fs::read_to_string(&path).ok()?;
    let fleet: mur_common::fleet::Fleet = serde_yaml_ng::from_str(&raw).ok()?;
    // Members and router are stored canonicalized (lowercase on-disk names), as
    // is `agent`, so an exact match is correct here.
    let is_member =
        fleet.members.iter().any(|m| m == agent) || fleet.router_or_concierge() == agent;
    is_member.then(|| name.to_string())
}

/// Derive the active team for a delegated turn from the fleet's `team_id` field.
///
/// Like `verified_active_fleet`, this reads the local fleet record rather than
/// accepting untrusted caller input. If the fleet has no `team_id`, or if the
/// channel is not a fleet channel, returns `None` (fail-closed).
fn verified_active_team(mur_home: &Path, channel_id: &str) -> Option<String> {
    let name = mur_common::fleet::fleet_name_from_channel_id(channel_id)?;
    let path = mur_home.join("fleets").join(name).join("fleet.yaml");
    let raw = std::fs::read_to_string(&path).ok()?;
    let fleet: mur_common::fleet::Fleet = serde_yaml_ng::from_str(&raw).ok()?;
    fleet.team_id
}

/// Append the specialist's reply to `channel_id` as `Agent{self}`, signed by the
/// specialist's identity (v3d-2 peer-writes-own).
#[allow(clippy::too_many_arguments)]
pub fn append_self_reply(
    mur_home: &Path,
    channel_id: &str,
    agent: &str,
    identity: &AgentIdentity,
    key_version: u32,
    reply_text: &str,
    task_id: &str,
    idem: Option<String>,
) -> anyhow::Result<()> {
    let svc = ChannelService::open(mur_home)?;
    svc.append_signed(
        channel_id,
        identity,
        key_version,
        ChannelActor::Agent {
            id: agent.to_string(),
        },
        EventKind::Message,
        serde_json::json!({ "text": reply_text, "task_id": task_id }),
        idem,
    )?;
    Ok(())
}

/// Extract the agent's reply text from a finished [`Task`](mur_common::a2a::Task):
/// the last message's first text part. Returns an empty string if the task has
/// no messages or the final message carries no text part.
pub(crate) fn reply_text_of(task: &mur_common::a2a::Task) -> String {
    task.messages
        .last()
        .and_then(|m| {
            m.parts.iter().find_map(|p| match p {
                MessagePart::Text { text } => Some(text.clone()),
                _ => None,
            })
        })
        .unwrap_or_default()
}

/// `channel/delegate` handler. Runs the agent turn exactly like `message/send`
/// (non-streaming `run_sync` path), then ALSO appends the reply to the channel
/// as a signed `Agent{self}` event via [`append_self_reply`] before returning
/// the `Task` JSON. The self-append is best-effort: a failure is logged but does
/// not fail the RPC (the turn already succeeded).
pub struct ChannelDelegateHandler {
    runner: Arc<TaskRunner>,
    identity: Arc<AgentIdentity>,
    agent: String,
    key_version: u32,
    mur_home: PathBuf,
    /// `turn/heartbeat` cadence; the constant in production, shortened by tests.
    heartbeat_interval: std::time::Duration,
}

impl ChannelDelegateHandler {
    pub fn new(
        runner: Arc<TaskRunner>,
        identity: Arc<AgentIdentity>,
        agent: String,
        key_version: u32,
        mur_home: PathBuf,
    ) -> Self {
        Self {
            runner,
            identity,
            agent,
            key_version,
            mur_home,
            heartbeat_interval: crate::protocol::heartbeat::HEARTBEAT_INTERVAL,
        }
    }

    /// Shorten the beat so a test can see one inside its budget.
    #[cfg(test)]
    pub(crate) fn with_heartbeat_interval(mut self, every: std::time::Duration) -> Self {
        self.heartbeat_interval = every;
        self
    }
}

#[async_trait]
impl MethodHandler for ChannelDelegateHandler {
    async fn handle(
        &self,
        params: Option<Value>,
        ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        let p = params.ok_or_else(|| HandlerError::InvalidParams("missing params".into()))?;
        // NEW vs message/send: a channel_id is required so we know where to
        // append the self-reply.
        let channel_id = p
            .get("channel_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| HandlerError::InvalidParams("missing channel_id".into()))?;
        // A delegate does not pass the conversation gate, and its signed reply
        // would land in the log (#3196). Refused before the model runs.
        if mur_channel::agent_log::AgentLogs::read(&self.mur_home)
            .get(&channel_id)
            .is_some()
        {
            return Err(HandlerError::ChannelNotConversation(channel_id));
        }
        let idem = p
            .get("idempotency_key")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        // Param parsing mirrors message/send: message → Message, optional
        // task_id and context.task_id → TaskSpec.
        let message: Message = serde_json::from_value(p["message"].clone())
            .map_err(|e| HandlerError::InvalidParams(format!("message: {e}")))?;
        let context_task_id = p
            .get("context")
            .and_then(|c| c.get("task_id"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        // Minted here when the caller did not supply one, because the turn has
        // to be marked unattended BEFORE it runs and the mark is keyed by task
        // id. `run_sync` honours a supplied id, so this is the same id the
        // reply carries.
        let task_id = p
            .get("task_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        // Before anything keyed by the id is marked, until it is all gone.
        let _live = self.runner.claim_task_id(&task_id)?;
        let spec = TaskSpec {
            // The fleet's target repo, same `context.cwd` as message/send.
            // Without it the turn ran in the agent's session dir and opened no
            // turn track, so parallel delegates shared one working tree.
            cwd: super::message_send::caller_cwd(&p),
            input: message,
            context_task_id,
            task_id: Some(task_id.clone()),
            // A fleet's shared channel is `fleet-<name>`; derive (and verify
            // membership of) the active fleet so the runtime injects only this
            // agent's own fleet's fleet-scoped skills. Untrusted/non-member/
            // non-fleet channel ids yield None (fail-closed).
            active_fleet: verified_active_fleet(&self.mur_home, &self.agent, &channel_id),
            // Derive the team id from the fleet record (if any) so team-scoped
            // skills inject for fleet members belonging to that team (fail-closed).
            active_team: verified_active_team(&self.mur_home, &channel_id),
            // A fleet router/member is synchronously dialing this delegate and
            // waiting on the reply — Interactive, same as message/send.
            intent: RequestIntent::Interactive,
            // channel/delegate does NOT support output_artifact_path (fleets
            // use the channel itself as the artifact transport). Future: wire
            // through if a caller needs a file alongside the channel event.
            output_artifact_path: None,
            attended: false,
            deadline_secs: super::message_send::caller_deadline_secs(&p),
            tool_allowlist: None,
            consult_scope: None,
            channel: None,
            session_override: None,
        };

        // Synchronous is not attended: the caller is a fleet router waiting on
        // a reply, not a human who can answer an approval prompt. Say so before
        // the turn runs, or a gated tool waits out `hitl.timeout_secs` against
        // a notifier nobody reads and the turn returns empty with nothing
        // naming approval as the cause.
        // Fail at dispatch, not after the budget (spec §3.8): a declared need
        // this runtime cannot offer ends the task before any model call, and
        // the router's step carries the grant command.
        let missing = self
            .runner
            .missing_tools(&super::message_send::declared_needs(&p));
        if let Some(msg) = super::message_send::preflight_missing(&self.agent, &missing) {
            let task = super::message_send::failed_task_before_start(
                Some(task_id.clone()),
                spec.input,
                "cannot_start",
                &msg,
            );
            return serde_json::to_value(&task).map_err(|e| HandlerError::Internal(e.to_string()));
        }

        // The fleet router dialing this delegate holds a 90 s idle timeout
        // (proto ≥ 2); beat so a long specialist turn is not mistaken for a
        // dead one.
        let _beat = ctx.notifier.as_ref().map(|n| {
            crate::protocol::heartbeat::spawn(n.clone(), task_id.clone(), self.heartbeat_interval)
        });
        self.runner.mark_unattended(&task_id).await;
        // #2150: one step of a fleet run. A call nobody can approve is refused
        // to the model and the turn goes on, so the step keeps its reply and
        // `synthesis`-style downstream steps still get their input.
        self.runner.mark_delegated(&task_id).await;

        // Run the turn (non-streaming path; v3d-2 does not need per-delta
        // forwarding for delegated specialist replies).
        let outcome = self.runner.run_sync(spec).await;
        self.runner.unregister_client_notifier(&task_id).await;
        // Only a Completed turn carries a genuine agent reply (`messages` =
        // [input, reply]); Failed/Cancelled tasks carry only the user input, so
        // appending their "last message" would sign the user's own text as the
        // specialist's reply. Skip the channel write for those — the RPC still
        // returns the Task so the caller sees the failure/cancellation.
        let completed = matches!(outcome, TaskOutcome::Completed(_));
        let task = outcome.into_task();

        // Append the specialist's own signed reply to the channel. Best-effort:
        // a completed turn must still be returned even if the channel write
        // fails (e.g. channel missing / store error).
        if completed {
            let reply = reply_text_of(&task);
            if let Err(e) = append_self_reply(
                &self.mur_home,
                &channel_id,
                &self.agent,
                &self.identity,
                self.key_version,
                &reply,
                &task.id,
                idem,
            ) {
                tracing::warn!(
                    error = %e,
                    channel_id = %channel_id,
                    agent = %self.agent,
                    task_id = %task.id,
                    "channel/delegate: failed to append self-reply to channel"
                );
            }
        }

        serde_json::to_value(&task).map_err(|e| HandlerError::Internal(e.to_string()))
    }
}

#[cfg(test)]
#[path = "channel_delegate_tests.rs"]
mod tests;
