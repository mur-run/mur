//! #2712: moving a running attended turn to the background.
//!
//! An attended turn's approvals time out after `hitl.timeout_secs` because
//! someone is presumed to be watching. Once the user sends the turn to the
//! background nobody is, so [`crate::hitl::parked::Parking`] marks the turn
//! and the gate parks an undecided call for a human instead (see
//! `tools/guarded.rs`). Nothing here decides an approval.
//!
//! The client that started the turn stops tracking it once it is moved, so
//! the reply becomes the runtime's to persist: [`TaskRunner::write_background_reply`]
//! appends it to the turn's channel, signed as this agent.

use super::TaskRunner;
use crate::protocol::a2a_server::HandlerError;

impl TaskRunner {
    /// Move a running turn to the background (`true`) or back to the
    /// foreground (`false`). Errors with `TaskNotFound` when no such turn is
    /// running, so a stale id never silently does nothing.
    pub async fn set_turn_background(
        &self,
        task_id: &str,
        background: bool,
    ) -> Result<(), HandlerError> {
        if !self.approval_sinks.lock().await.contains_key(task_id) {
            return Err(HandlerError::TaskNotFound(task_id.to_string()));
        }
        // Past the point where the turn decided who writes its reply: it is
        // over in all but name, and its reply goes to the client that is
        // still waiting for it.
        if !self.parking().set_background(task_id, background) {
            return Err(HandlerError::TaskAlreadyCompleted(task_id.to_string()));
        }
        // The turn may have ended between the check and the write; its window
        // is closed by then, so the flag would otherwise outlive it.
        if background && !self.approval_sinks.lock().await.contains_key(task_id) {
            self.parking().forget_background(task_id);
            return Err(HandlerError::TaskNotFound(task_id.to_string()));
        }
        Ok(())
    }
}

impl TaskRunner {
    /// Whether a backgrounded channel turn's reply is written here: only with
    /// a channel signer. The client keeps the write otherwise
    /// (`turn/background` says which, so nothing is written twice or never).
    pub fn writes_background_replies(&self) -> bool {
        self.channel_conversations
            .as_ref()
            .is_some_and(|cc| cc.signer.is_some())
    }
}

/// What a backgrounded channel turn leaves in its channel.
pub(super) struct BackgroundReply<'a> {
    pub task_id: &'a str,
    pub channel_id: &'a str,
    pub end: mur_common::channel::BackgroundEnd,
    /// The reply before its settlement card — the same text murmur persists
    /// for an attended turn, and what the channel cache's provisional tail
    /// holds, so the next turn's reconcile confirms it — or the
    /// `turn ended: …` marker for a turn that did not complete.
    pub text: &'a str,
}

impl TaskRunner {
    /// #2712: persist a backgrounded turn's reply into its channel, because
    /// no client is left to. Signed `Agent{self}` with this agent's key and
    /// keyed by the task id, so a retried append is a no-op. Best effort, like
    /// every other runtime channel write: a failure is audited and the turn's
    /// own outcome stands.
    ///
    /// Only for turns [`crate::hitl::parked::Parking::owns_reply`] says are
    /// the runtime's; an attended turn's reply stays the client's to write.
    pub(super) fn write_background_reply(&self, r: BackgroundReply<'_>) {
        use super::channel_conversation::AUDIT;
        use mur_common::channel::{
            BACKGROUND_REPLY_PAYLOAD_KEY, ChannelActor, EventKind, background_reply_idempotency_key,
        };
        let Some(cc) = &self.channel_conversations else {
            return;
        };
        let Some((identity, kv)) = &cc.signer else {
            tracing::warn!(
                target: AUDIT,
                task_id = r.task_id,
                channel_id = r.channel_id,
                "background reply not written: this runtime has no channel signer"
            );
            return;
        };
        let svc = match mur_channel::ChannelService::open(&cc.mur_home) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(target: AUDIT, task_id = r.task_id, "background reply not written: {e:#}");
                return;
            }
        };
        let payload = serde_json::json!({
            "text": r.text,
            "task_id": r.task_id,
            BACKGROUND_REPLY_PAYLOAD_KEY: r.end,
        });
        if let Err(e) = svc.append_signed(
            r.channel_id,
            identity,
            *kv,
            ChannelActor::Agent {
                id: self.agent_name.clone(),
            },
            EventKind::Message,
            payload,
            Some(background_reply_idempotency_key(r.task_id)),
        ) {
            tracing::warn!(
                target: AUDIT,
                task_id = r.task_id,
                channel_id = r.channel_id,
                "background reply not written: {e:#}"
            );
        }
    }
}
