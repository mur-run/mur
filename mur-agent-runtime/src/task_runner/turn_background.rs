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
    ///
    /// `Ok(true)` = the runtime writes the turn's reply into its channel;
    /// `Ok(false)` = the client keeps the write (brought back, no channel
    /// signer, or a turn with no channel to write into). Decided under the
    /// same lock as the flag, so it cannot go stale before it is answered.
    pub async fn set_turn_background(
        &self,
        task_id: &str,
        background: bool,
    ) -> Result<bool, HandlerError> {
        // Held across the check AND the flag write. The turn's end removes its
        // sink under this same lock, after `settle_reply`, so the answer below
        // is final: `Ok` with `background` means the turn had not settled and
        // will find the write owned; any refusal means it never will. A
        // re-check after the write (and undoing it) answered `Err` for a turn
        // that had already written its reply, and the client wrote it again.
        let sinks = self.approval_sinks.lock().await;
        if !sinks.contains_key(task_id) {
            return Err(HandlerError::TaskNotFound(task_id.to_string()));
        }
        // Past the point where the turn decided who writes its reply: it is
        // over in all but name, and its reply goes to the client that is
        // still waiting for it.
        // The channel answer comes out of the same Parking lock as the flag
        // write: read separately, a turn closing in between (which forgets
        // its channel) answered `false` for a reply the runtime then wrote.
        let Some(has_channel) = self.parking().set_background(task_id, background) else {
            return Err(HandlerError::TaskAlreadyCompleted(task_id.to_string()));
        };
        let writes = background && self.writes_background_replies() && has_channel;
        #[cfg(test)]
        handoff_pause::wait().await;
        drop(sinks);
        Ok(writes)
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

/// Attempts at a backgrounded turn's channel write before it is spooled.
pub(super) const BACKGROUND_REPLY_WRITE_ATTEMPTS: usize = 3;
/// Wait before the second attempt, doubled before each later one: a write
/// refused by a contended lock is not retried into the same contention.
pub(super) const BACKGROUND_REPLY_RETRY_DELAY: std::time::Duration =
    std::time::Duration::from_millis(50);

/// What a background reply write needs, owned, so it runs on a blocking
/// thread: the channel append, the spool's fsyncs and the replay before it
/// are all file and SQLite I/O, and must not hold an async worker.
#[derive(Clone)]
pub(super) struct ReplyWriter {
    pub(super) mur_home: std::path::PathBuf,
    pub(super) agent: String,
    pub(super) signer: Option<super::channel_conversation::RefusalSigner>,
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
    /// The channel event the turn answers (`context.channel_seq`).
    pub reply_to_seq: u64,
    /// Marked with `mur_common::channel::DECLINED_KEY`.
    pub declined: bool,
}

impl TaskRunner {
    /// The owned writer for this runtime's background replies; `None` when it
    /// serves no channel conversations.
    pub(super) fn reply_writer(&self) -> Option<ReplyWriter> {
        let cc = self.channel_conversations.as_ref()?;
        Some(ReplyWriter {
            mur_home: cc.mur_home.clone(),
            agent: self.agent_name.clone(),
            signer: cc.signer.clone(),
        })
    }

    /// [`ReplyWriter::write`] on the calling thread. The turn path goes
    /// through `settle_background_reply`, which moves it to a blocking thread.
    pub(super) fn write_background_reply(&self, r: BackgroundReply<'_>) {
        if let Some(w) = self.reply_writer() {
            w.write(r);
        }
    }
}

impl ReplyWriter {
    /// #2712: persist a backgrounded turn's reply into its channel, because
    /// no client is left to. Signed `Agent{self}` with this agent's key and
    /// keyed by the task id, so a retried append is a no-op. Best effort, like
    /// every other runtime channel write: a failure is audited and the turn's
    /// own outcome stands.
    ///
    /// Only for turns [`crate::hitl::parked::Parking::owns_reply`] says are
    /// the runtime's; an attended turn's reply stays the client's to write.
    ///
    /// A reply the channel keeps refusing is spooled and raised as an open
    /// item (`super::background_spool`); replies spooled earlier are retried
    /// first, since a write going through now says the channel is back.
    ///
    /// Blocking: file and SQLite I/O plus the retry waits. Call it from a
    /// blocking thread, never on an async worker.
    pub(super) fn write(&self, r: BackgroundReply<'_>) {
        use super::channel_conversation::AUDIT;
        use mur_common::channel::{BACKGROUND_REPLY_PAYLOAD_KEY, REPLY_TO_SEQ_PAYLOAD_KEY};
        if self.signer.is_none() {
            tracing::warn!(
                target: AUDIT,
                task_id = r.task_id,
                channel_id = r.channel_id,
                "background reply not written: this runtime has no channel signer"
            );
            return;
        }
        self.replay_spooled();
        // The gate refused a turn naming an agent's own log; its "turn ended"
        // line must not land there either (#3196). Not spooled: a retry would
        // be refused for good.
        if let Err(e) =
            mur_channel::agent_log::AgentLogs::read(&self.mur_home).refuse_chat(r.channel_id)
        {
            tracing::warn!(
                target: AUDIT,
                task_id = r.task_id,
                error = %e,
                "background reply not written"
            );
            return;
        }
        let mut payload = serde_json::json!({
            "text": r.text,
            "task_id": r.task_id,
            BACKGROUND_REPLY_PAYLOAD_KEY: r.end,
            REPLY_TO_SEQ_PAYLOAD_KEY: r.reply_to_seq,
        });
        if r.declined {
            payload[mur_common::channel::DECLINED_KEY] = true.into();
        }
        let mut last_err = None;
        let mut delay = BACKGROUND_REPLY_RETRY_DELAY;
        for attempt in 0..BACKGROUND_REPLY_WRITE_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(delay);
                delay = delay.saturating_mul(2);
            }
            match self.append(r.channel_id, r.task_id, &payload) {
                Ok(()) => return,
                Err(e) => last_err = Some(e),
            }
        }
        let e = last_err.map(|e| format!("{e:#}")).unwrap_or_default();
        // No client is left to write it either: keep it on disk and in front
        // of the user, not only in an audit line.
        self.spool_unwritten(r.channel_id, r.task_id, &payload, &e);
    }

    /// One signed, keyed append of a background reply: `Agent{self}`, under
    /// [`mur_common::channel::background_reply_idempotency_key`], so a retry
    /// after a write that did land is a no-op. Errors without a signer.
    pub(super) fn append(
        &self,
        channel_id: &str,
        task_id: &str,
        payload: &serde_json::Value,
    ) -> anyhow::Result<()> {
        use mur_common::channel::{ChannelActor, EventKind, background_reply_idempotency_key};
        let Some((identity, kv)) = &self.signer else {
            anyhow::bail!("this runtime has no channel signer");
        };
        let svc = mur_channel::ChannelService::open(&self.mur_home)?;
        svc.append_signed(
            channel_id,
            identity,
            *kv,
            ChannelActor::Agent {
                id: self.agent.clone(),
            },
            EventKind::Message,
            payload.clone(),
            Some(background_reply_idempotency_key(task_id)),
        )?;
        Ok(())
    }
}

/// Test-only seam: hold `set_turn_background` between the flag write and the
/// answer, so a test can land the turn's end exactly in that window instead
/// of hoping a scheduler does.
#[cfg(test)]
pub(super) mod handoff_pause {
    use std::cell::RefCell;
    use tokio::sync::oneshot;

    /// `(reached, resume)`: signalled on arrival, awaited before going on.
    type Pause = (oneshot::Sender<()>, oneshot::Receiver<()>);

    tokio::task_local! {
        static PAUSE: RefCell<Option<Pause>>;
    }

    /// Run `fut` with the pause armed for its first handoff.
    pub async fn armed<F: std::future::Future>(pause: Pause, fut: F) -> F::Output {
        PAUSE.scope(RefCell::new(Some(pause)), fut).await
    }

    pub(super) async fn wait() {
        if let Ok(Some((reached, resume))) = PAUSE.try_with(|p| p.borrow_mut().take()) {
            let _ = reached.send(());
            let _ = resume.await;
        }
    }
}
