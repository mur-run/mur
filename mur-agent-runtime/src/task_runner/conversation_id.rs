//! The id a model request carries for its conversation
//! ([`crate::llm::LlmRequest::conversation_id`]).
//!
//! `context.task_id` cannot serve: it names the PREVIOUS reply, so it changes
//! every turn. [`ConversationRoots`] follows it back to where the conversation
//! began. In memory only: after a restart a conversation gets one new id,
//! which costs one cold prompt.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use sha2::{Digest, Sha256};

use super::{MAX_REGISTRY_ENTRIES, TaskRunner, TaskSpec};

/// Turn id → the key its conversation began with.
#[derive(Debug, Default)]
pub(super) struct ConversationRoots(Mutex<Roots>);

#[derive(Debug, Default)]
struct Roots {
    by_turn: HashMap<String, String>,
    /// Oldest first, for eviction.
    order: VecDeque<String>,
}

impl ConversationRoots {
    /// Record `turn`. A channel turn's history is keyed by its channel, so the
    /// channel is its root; any other turn inherits the root of the turn it
    /// continues, or starts one.
    fn begin(&self, turn: &str, parent: Option<&str>, channel: Option<&str>) {
        let mut r = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let root = match (channel, parent) {
            (Some(c), _) => format!("channel:{c}"),
            (None, Some(p)) => r.by_turn.get(p).cloned().unwrap_or_else(|| p.to_string()),
            (None, None) => turn.to_string(),
        };
        if r.by_turn.insert(turn.to_string(), root).is_none() {
            r.order.push_back(turn.to_string());
            while r.order.len() > MAX_REGISTRY_ENTRIES {
                if let Some(old) = r.order.pop_front() {
                    r.by_turn.remove(&old);
                }
            }
        }
    }

    fn get(&self, turn: &str) -> Option<String> {
        let r = self.0.lock().unwrap_or_else(|e| e.into_inner());
        r.by_turn.get(turn).cloned()
    }
}

impl TaskRunner {
    pub(super) fn begin_conversation_turn(&self, turn: &str, spec: &TaskSpec) {
        self.conversation_roots.begin(
            turn,
            spec.context_task_id.as_deref(),
            spec.channel.as_ref().map(|c| c.channel_id.as_str()),
        );
    }

    /// Hashed, because it leaves the machine and a channel id can carry a
    /// name; the agent is part of it, because agents sharing a channel do not
    /// share a prompt.
    pub(super) fn conversation_id(&self, turn: &str) -> String {
        let root = self.conversation_roots.get(turn);
        let mut h = Sha256::new();
        h.update(self.agent_name.as_bytes());
        h.update([0]);
        h.update(root.as_deref().unwrap_or(turn).as_bytes());
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&h.finalize()[..16]);
        uuid::Builder::from_random_bytes(bytes)
            .into_uuid()
            .to_string()
    }
}
