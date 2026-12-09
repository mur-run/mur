//! Per-session `/model` and `/effort` choices.
//!
//! Every murmur window of one agent dials the same runtime. Before this, a
//! window's `/model` swapped the runtime's one client and its `/effort` set
//! the runner's one effort, so every other window changed with it. Now a
//! caller that names a `session_id` on `model/set` / `effort/set` gets its
//! choice stored here, keyed by that id, and its `message/send` turns that
//! carry the same id run with it ([`TurnOverride`]). Calls without an id keep
//! the old agent-wide meaning (`mur agent dial`, older clients).
//!
//! Setting is owner-gated (`model/set` and `effort/set` are owner methods);
//! `message/send` only names a session. A peer that guessed a window's random
//! id would get the model the owner chose for it, nothing it picked itself.
//!
//! Held in memory only: a restarted runtime forgets every session, and
//! murmur re-applies its choice when it sees the runtime changed.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use crate::llm::LlmClient;
use crate::task_runner::turn_override::TurnOverride;

/// Sessions remembered at once — a bound on a map that would otherwise grow
/// one entry per window ever opened. Eviction takes the session that went
/// longest without a turn or a set, so a window in use is not dropped while
/// windows idle longer than it remain.
const MAX_SESSIONS: usize = 256;

#[derive(Default)]
struct Entry {
    model_ref: Option<String>,
    client: Option<Arc<dyn LlmClient>>,
    effort: Option<mur_common::llm::Effort>,
}

#[derive(Default)]
struct Inner {
    map: HashMap<String, Entry>,
    /// Least recently used first, for eviction past [`MAX_SESSIONS`].
    order: VecDeque<String>,
}

impl Inner {
    /// Mark `session` the most recently used.
    fn touch(&mut self, session: &str) {
        if let Some(i) = self.order.iter().position(|s| s == session)
            && let Some(s) = self.order.remove(i)
        {
            self.order.push_back(s);
        }
    }
}

#[derive(Default)]
pub struct SessionOverrides {
    inner: Mutex<Inner>,
}

impl SessionOverrides {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn with_entry(&self, session: &str, f: impl FnOnce(&mut Entry)) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.map.contains_key(session) {
            g.touch(session);
        } else {
            g.order.push_back(session.to_string());
            while g.order.len() > MAX_SESSIONS {
                if let Some(old) = g.order.pop_front() {
                    g.map.remove(&old);
                }
            }
        }
        f(g.map.entry(session.to_string()).or_default());
        // An entry that overrides nothing is the same as no entry.
        if let Some(e) = g.map.get(session)
            && e.client.is_none()
            && e.effort.is_none()
        {
            g.map.remove(session);
            g.order.retain(|s| s != session);
        }
    }

    /// Set (or with `None`, clear) the session's model.
    pub fn set_model(&self, session: &str, model: Option<(String, Arc<dyn LlmClient>)>) {
        self.with_entry(session, |e| match model {
            Some((r, c)) => {
                e.model_ref = Some(r);
                e.client = Some(c);
            }
            None => {
                e.model_ref = None;
                e.client = None;
            }
        });
    }

    /// Set (or with `None`, clear) the session's effort.
    pub fn set_effort(&self, session: &str, effort: Option<mur_common::llm::Effort>) {
        self.with_entry(session, |e| e.effort = effort);
    }

    /// The session's model ref, if it chose one.
    pub fn model_ref(&self, session: &str) -> Option<String> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.map.get(session).and_then(|e| e.model_ref.clone())
    }

    /// What a turn of `session` should run with; `None` when it chose nothing.
    /// Counts as a use: the session moves to the back of the eviction line.
    pub(crate) fn for_turn(&self, session: &str) -> Option<TurnOverride> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let ov = g.map.get(session).map(|e| TurnOverride {
            client: e.client.clone(),
            effort: e.effort,
        })?;
        g.touch(session);
        Some(ov)
    }
}

/// `params.session_id`, when the caller sent a non-empty one.
pub fn session_id(params: &serde_json::Value) -> Option<&str> {
    params
        .get("session_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_common::llm::Effort;

    #[test]
    fn sessions_do_not_see_each_other() {
        let s = SessionOverrides::new();
        s.set_effort("a", Some(Effort::Low));
        assert_eq!(s.for_turn("a").unwrap().effort, Some(Effort::Low));
        assert!(s.for_turn("b").is_none());
    }

    #[test]
    fn clearing_everything_drops_the_entry() {
        let s = SessionOverrides::new();
        s.set_effort("a", Some(Effort::Low));
        s.set_effort("a", None);
        assert!(s.for_turn("a").is_none());
        assert!(s.inner.lock().unwrap().order.is_empty());
    }

    #[test]
    fn the_oldest_session_is_evicted_past_the_cap() {
        let s = SessionOverrides::new();
        for i in 0..=MAX_SESSIONS {
            s.set_effort(&format!("s{i}"), Some(Effort::Low));
        }
        assert!(s.for_turn("s0").is_none());
        assert!(s.for_turn(&format!("s{MAX_SESSIONS}")).is_some());
        assert_eq!(s.inner.lock().unwrap().map.len(), MAX_SESSIONS);
    }

    /// Review finding: eviction was by insertion order, so the window opened
    /// first lost its choice even while it was the one being used.
    #[test]
    fn a_session_in_use_outlives_idle_ones_past_the_cap() {
        let s = SessionOverrides::new();
        s.set_effort("busy", Some(Effort::Low));
        for i in 0..MAX_SESSIONS {
            s.set_effort(&format!("s{i}"), Some(Effort::Low));
            assert!(s.for_turn("busy").is_some(), "evicted at s{i}");
        }
        assert!(s.for_turn("s0").is_none(), "the idle oldest went instead");
        assert_eq!(s.inner.lock().unwrap().map.len(), MAX_SESSIONS);
    }

    #[test]
    fn an_empty_session_id_is_no_session() {
        assert_eq!(session_id(&serde_json::json!({"session_id": ""})), None);
        assert_eq!(session_id(&serde_json::json!({})), None);
        assert_eq!(
            session_id(&serde_json::json!({"session_id": "w1"})),
            Some("w1")
        );
    }
}
