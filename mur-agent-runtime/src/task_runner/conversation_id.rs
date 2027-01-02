//! The id a model request carries for its conversation
//! ([`crate::llm::LlmRequest::conversation_id`]).
//!
//! `context.task_id` cannot serve: it names the PREVIOUS reply, so it changes
//! every turn. [`ConversationIds`] hands each turn the id of the turn it
//! continues. In memory only: after a restart a conversation gets one new id,
//! which costs one cold prompt.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::Mutex;

use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::MAX_REGISTRY_ENTRIES;

/// A turn id's digest. Callers choose turn ids, so keeping them as sent would
/// leave the table's size to the caller.
type TurnKey = [u8; 32];

/// Turn → the id of its conversation.
#[derive(Debug, Default)]
pub(super) struct ConversationIds(Mutex<Ids>);

#[derive(Debug, Default)]
struct Ids {
    by_turn: HashMap<TurnKey, Uuid>,
    /// Oldest first, for eviction.
    order: VecDeque<TurnKey>,
}

/// What a conversation is named after. The two are hashed apart, so a task id
/// spelled like a channel is still not that channel.
enum Root<'a> {
    Channel(&'a str),
    Turn(&'a str),
}

impl Root<'_> {
    /// Hashed, because it leaves the machine and a channel id can carry a
    /// name; the agent is part of it, because agents sharing a channel do not
    /// share a prompt.
    fn id(&self, agent: &str) -> Uuid {
        let (kind, name) = match self {
            Root::Channel(c) => ("channel", c),
            Root::Turn(t) => ("turn", t),
        };
        let mut h = Sha256::new();
        for part in [agent, kind] {
            h.update(part.as_bytes());
            h.update([0]);
        }
        h.update(name.as_bytes());
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&h.finalize()[..16]);
        uuid::Builder::from_random_bytes(bytes).into_uuid()
    }
}

impl ConversationIds {
    /// Record `turn` and return its conversation's id. A channel turn's
    /// history is keyed by its channel, so the channel names it; any other
    /// turn continues its parent's conversation, or starts one.
    pub(super) fn begin(
        &self,
        agent: &str,
        turn: &str,
        parent: Option<&str>,
        channel: Option<&str>,
    ) -> Uuid {
        let key = |id: &str| -> TurnKey { Sha256::digest(id.as_bytes()).into() };
        let mut ids = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let id = match (channel, parent) {
            (Some(c), _) => Root::Channel(c).id(agent),
            (None, Some(p)) => match ids.by_turn.get(&key(p)) {
                Some(known) => *known,
                None => Root::Turn(p).id(agent),
            },
            (None, None) => Root::Turn(turn).id(agent),
        };
        let turn = key(turn);
        if ids.by_turn.insert(turn, id).is_none() {
            ids.order.push_back(turn);
            while ids.order.len() > MAX_REGISTRY_ENTRIES {
                if let Some(old) = ids.order.pop_front() {
                    ids.by_turn.remove(&old);
                }
            }
        }
        id
    }
}

tokio::task_local! {
    static CURRENT: Uuid;
}

/// Run `fut` (one turn's generation) as part of conversation `id`. Bound to
/// the turn like [`super::turn_override`], so its calls all carry one id even
/// if its record is evicted meanwhile.
pub(super) async fn scope<F: Future>(id: Uuid, fut: F) -> F::Output {
    CURRENT.scope(id, fut).await
}

/// The conversation of the turn being run, if any.
pub(super) fn current() -> Option<String> {
    CURRENT.try_with(Uuid::to_string).ok()
}
