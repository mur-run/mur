//! This window's own `/model` and `/effort`.
//!
//! Every murmur window of one agent dials the same runtime, so a choice the
//! runtime held agent-wide changed every window at once. Each window now
//! carries a random `session_id` on `model/set`, `effort/set` and every
//! `message/send`; the runtime keys the choice by it, so it applies to this
//! window's turns only.
//!
//! The runtime holds those choices in memory. When it restarts they are
//! gone, so before each turn this module compares the runtime's start
//! (`running.lock` pid + `started_at`) with the one the choices were sent
//! to and, if it changed, sends them again.

use std::path::Path;

use anyhow::Result;
use serde_json::{Value, json};

use crate::a2a_dial::{DialMode, dial_method};

/// The params key every session-scoped call carries.
pub(crate) const SESSION_PARAM: &str = "session_id";

/// One window's choices, plus which runtime start last received them.
#[derive(Debug, Clone)]
pub struct SessionChoice {
    pub id: String,
    pub model_ref: Option<String>,
    pub effort: Option<mur_common::llm::Effort>,
    /// `pid@started_at` of the runtime that holds them; `None` = not sent.
    applied_to: Option<String>,
}

impl Default for SessionChoice {
    fn default() -> Self {
        Self {
            id: format!("murmur-{}", uuid::Uuid::now_v7()),
            model_ref: None,
            effort: None,
            applied_to: None,
        }
    }
}

/// Identity of the running runtime start, or `None` when none is running.
fn runtime_start(home: &Path, agent: &str) -> Option<String> {
    let lock = home.join("agents").join(agent).join("running.lock");
    let l = mur_common::lock_file::read(&lock).ok()??;
    Some(format!("{}@{}", l.pid, l.started_at))
}

impl SessionChoice {
    fn chose_anything(&self) -> bool {
        self.model_ref.is_some() || self.effort.is_some()
    }

    /// Tag `params` with this window's session id.
    pub fn tag(&self, params: &mut Value) {
        if let Some(o) = params.as_object_mut() {
            o.insert(SESSION_PARAM.to_string(), json!(self.id));
        }
    }

    /// `model/set` params for this window.
    pub fn model_params(&self, model_ref: &str) -> Value {
        json!({ "model_ref": model_ref, SESSION_PARAM: self.id })
    }

    /// `effort/set` params for this window.
    pub fn effort_params(&self, level: &str) -> Value {
        json!({ "level": level, SESSION_PARAM: self.id })
    }

    /// Ready a turn's `message/send` params: tag them with this window's
    /// session, and hand back what must be resent first if the runtime
    /// restarted since this window chose anything.
    pub fn prepare(&mut self, home: &Path, agent: &str, params: &mut Value) -> Option<Reapply> {
        self.tag(params);
        self.take_reapply(home, agent)
    }

    /// Record that the runtime now running holds what was just sent.
    pub fn mark_applied(&mut self, home: &Path, agent: &str) {
        self.applied_to = runtime_start(home, agent);
    }

    /// Whether the runtime running now is not the one that got the choices.
    fn needs_reapply(&self, now: Option<&str>) -> bool {
        self.chose_anything() && now.is_some() && self.applied_to.as_deref() != now
    }

    /// Before a turn: if the runtime restarted since the choices were sent,
    /// hand back what to resend and mark it sent. Only a file read here; the
    /// dials run on the turn's stream thread ([`Reapply::run`]) so a slow
    /// runtime never freezes the window.
    pub fn take_reapply(&mut self, home: &Path, agent: &str) -> Option<Reapply> {
        let now = runtime_start(home, agent);
        if !self.needs_reapply(now.as_deref()) {
            return None;
        }
        self.applied_to = now;
        Some(Reapply {
            choice: self.clone(),
        })
    }
}

/// Choices to resend to a restarted runtime before this window's next turn.
#[derive(Debug, Clone)]
pub struct Reapply {
    choice: SessionChoice,
}

impl Reapply {
    /// Resend; `Some(note)` for the transcript when a resend failed, so the
    /// user knows this turn runs on the agent's own setting.
    pub fn run(&self, home: &Path, agent: &str) -> Option<String> {
        let c = &self.choice;
        let mut failed = Vec::new();
        if let Some(m) = &c.model_ref
            && let Err(e) = dial(home, agent, "model/set", c.model_params(m))
        {
            failed.push(format!("model {m}: {e:#}"));
        }
        if let Some(e) = c.effort
            && let Err(err) = dial(home, agent, "effort/set", c.effort_params(e.as_str()))
        {
            failed.push(format!("effort {}: {err:#}", e.as_str()));
        }
        (!failed.is_empty()).then(|| {
            format!(
                "agent restarted; couldn't restore this window's {} — this turn uses the agent's",
                failed.join(", ")
            )
        })
    }
}

fn dial(home: &Path, agent: &str, method: &str, params: Value) -> Result<Value> {
    dial_method(home, agent, method, params, DialMode::RequireRunning)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_window_gets_its_own_id() {
        assert_ne!(SessionChoice::default().id, SessionChoice::default().id);
    }

    #[test]
    fn tag_adds_the_session_id() {
        let c = SessionChoice::default();
        let mut p = json!({"message": {}});
        c.tag(&mut p);
        assert_eq!(p[SESSION_PARAM], json!(c.id));
    }

    #[test]
    fn reapply_only_when_something_was_chosen_and_the_runtime_changed() {
        let mut c = SessionChoice::default();
        assert!(!c.needs_reapply(Some("1@t")), "nothing chosen");
        c.model_ref = Some("fast".into());
        assert!(c.needs_reapply(Some("1@t")), "never sent");
        c.applied_to = Some("1@t".into());
        assert!(!c.needs_reapply(Some("1@t")), "same runtime");
        assert!(c.needs_reapply(Some("2@u")), "restarted");
        assert!(!c.needs_reapply(None), "not running: nothing to send to");
    }
}
