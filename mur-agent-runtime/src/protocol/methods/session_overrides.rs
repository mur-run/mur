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
//! murmur re-applies its choice when it sees the runtime changed. A window
//! cannot see the two other ways its entry stops matching — eviction past
//! [`MAX_SESSIONS`], and an older resend landing after a newer choice — so
//! each turn also says what it expects ([`SessionOverrides::for_turn_expecting`])
//! and is refused, not run on the wrong setting, when that is not held.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use mur_common::session_choice::{
    EXPECT_EFFORT, EXPECT_MODEL, EXPECT_PARAM, MISMATCH_MARKER, SESSION_PARAM,
};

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
        let known = g.map.contains_key(session);
        let mut entry = g.map.remove(session).unwrap_or_default();
        f(&mut entry);
        // An entry that overrides nothing is the same as no entry — decided
        // before making room, so clearing a session that holds nothing never
        // evicts one that does.
        if entry.client.is_none() && entry.effort.is_none() {
            g.order.retain(|s| s != session);
            return;
        }
        g.map.insert(session.to_string(), entry);
        if known {
            g.touch(session);
            return;
        }
        g.order.push_back(session.to_string());
        while g.order.len() > MAX_SESSIONS {
            if let Some(old) = g.order.pop_front() {
                g.map.remove(&old);
            }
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
        self.for_turn_expecting(session, None).ok().flatten()
    }

    /// [`Self::for_turn`], refusing when the caller named what it believes
    /// this session holds and that is not what is held — the session was
    /// evicted past [`MAX_SESSIONS`], or an older resend landed after a newer
    /// choice. Checked and read under one lock, so the turn runs on exactly
    /// what was compared. The error leads with [`MISMATCH_MARKER`].
    pub(crate) fn for_turn_expecting(
        &self,
        session: &str,
        want: Option<&Expected>,
    ) -> Result<Option<TurnOverride>, String> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = g.map.get(session);
        let held = Expected {
            model_ref: entry.and_then(|e| e.model_ref.clone()),
            effort: entry.and_then(|e| e.effort),
        };
        if let Some(want) = want
            && *want != held
        {
            return Err(format!(
                "{MISMATCH_MARKER}: this session holds {held}, the caller expected {want}"
            ));
        }
        let Some(ov) = entry.map(|e| TurnOverride {
            client: e.client.clone(),
            effort: e.effort,
        }) else {
            return Ok(None);
        };
        g.touch(session);
        Ok(Some(ov))
    }
}

/// What a caller believes its session holds ([`EXPECT_PARAM`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    pub model_ref: Option<String>,
    pub effort: Option<mur_common::llm::Effort>,
}

impl std::fmt::Display for Expected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "model {} / effort {}",
            self.model_ref.as_deref().unwrap_or("<agent's>"),
            self.effort.map(|e| e.as_str()).unwrap_or("<agent's>")
        )
    }
}

/// `params.session_expect`, when the caller sent one. An effort level this
/// runtime does not know parses as "none", which then fails the comparison
/// rather than passing it.
pub fn expected(params: &serde_json::Value) -> Option<Expected> {
    let e = params.get(EXPECT_PARAM)?.as_object()?;
    Some(Expected {
        model_ref: e
            .get(EXPECT_MODEL)
            .and_then(|v| v.as_str())
            .map(str::to_string),
        effort: e
            .get(EXPECT_EFFORT)
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse().ok()),
    })
}

/// `params.session_id`, when the caller sent a non-empty one.
pub fn session_id(params: &serde_json::Value) -> Option<&str> {
    params
        .get(SESSION_PARAM)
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

    /// Review finding: clearing a session the table never held made room
    /// for it first, dropping a live session's choice for nothing.
    #[test]
    fn clearing_an_unknown_session_evicts_nobody_at_the_cap() {
        let s = SessionOverrides::new();
        for i in 0..MAX_SESSIONS {
            s.set_effort(&format!("s{i}"), Some(Effort::Low));
        }
        s.set_effort("never-seen", None);
        s.set_model("never-seen", None);
        assert!(s.for_turn("s0").is_some(), "the oldest was evicted");
        let g = s.inner.lock().unwrap();
        assert_eq!((g.map.len(), g.order.len()), (MAX_SESSIONS, MAX_SESSIONS));
    }

    fn want(model_ref: Option<&str>, effort: Option<Effort>) -> Expected {
        Expected {
            model_ref: model_ref.map(str::to_string),
            effort,
        }
    }

    /// Review finding: an evicted window kept sending turns that silently ran
    /// on the agent's setting. A turn that says what it expects is refused.
    #[test]
    fn a_turn_expecting_an_evicted_choice_is_refused() {
        let s = SessionOverrides::new();
        for i in 0..=MAX_SESSIONS {
            s.set_effort(&format!("s{i}"), Some(Effort::Low));
        }
        let w = want(None, Some(Effort::Low));
        let err = s
            .for_turn_expecting("s0", Some(&w))
            .map(|_| ())
            .expect_err("evicted");
        assert!(err.starts_with(MISMATCH_MARKER), "{err}");
        // Sent again, the same turn runs on it.
        s.set_effort("s0", Some(Effort::Low));
        let ov = s.for_turn_expecting("s0", Some(&w)).unwrap().unwrap();
        assert_eq!(ov.effort, Some(Effort::Low));
    }

    /// Review finding: a resend of an older choice could land after a newer
    /// one and the window never learned the runtime held the old one.
    #[test]
    fn a_turn_expecting_a_newer_choice_than_is_held_is_refused() {
        let s = SessionOverrides::new();
        s.set_effort("w", Some(Effort::High)); // the newer choice
        s.set_effort("w", Some(Effort::Low)); // the stale resend, landing last
        let err = s
            .for_turn_expecting("w", Some(&want(None, Some(Effort::High))))
            .map(|_| ())
            .expect_err("stale");
        assert!(err.contains("effort low"), "{err}");
        assert!(err.contains("effort high"), "{err}");
    }

    #[test]
    fn a_turn_that_expects_nothing_is_never_refused() {
        let s = SessionOverrides::new();
        assert!(s.for_turn_expecting("gone", None).unwrap().is_none());
        s.set_effort("w", Some(Effort::Low));
        assert!(s.for_turn_expecting("w", None).unwrap().is_some());
    }

    #[test]
    fn expected_reads_the_callers_view() {
        let p = serde_json::json!({ EXPECT_PARAM: { EXPECT_MODEL: "fast", EXPECT_EFFORT: null } });
        assert_eq!(expected(&p), Some(want(Some("fast"), None)));
        assert_eq!(expected(&serde_json::json!({})), None);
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
