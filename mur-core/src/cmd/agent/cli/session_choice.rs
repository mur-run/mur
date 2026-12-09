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
use std::sync::{Arc, Mutex};

use anyhow::Result;
use serde_json::{Value, json};

use crate::a2a_dial::{DialMode, dial_method};

/// The params key every session-scoped call carries.
pub(crate) const SESSION_PARAM: &str = "session_id";

/// Which runtime start (`pid@started_at`) holds each half of the choice.
/// Tracked per half: a restart followed by a fresh `/model` must still
/// resend the `/effort`, and the other way round.
#[derive(Debug, Default)]
struct Applied {
    model: Option<String>,
    effort: Option<String>,
}

/// One window's choices, plus which runtime start last received them.
#[derive(Debug, Clone)]
pub struct SessionChoice {
    pub id: String,
    pub model_ref: Option<String>,
    pub effort: Option<mur_common::llm::Effort>,
    /// Shared with in-flight [`Reapply`]s, which record a resend only once
    /// it succeeded — a failed one is retried on the next turn.
    applied: Arc<Mutex<Applied>>,
}

impl Default for SessionChoice {
    fn default() -> Self {
        Self {
            id: format!("murmur-{}", uuid::Uuid::now_v7()),
            model_ref: None,
            effort: None,
            applied: Arc::default(),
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
    fn applied(&self) -> std::sync::MutexGuard<'_, Applied> {
        self.applied.lock().unwrap_or_else(|e| e.into_inner())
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

    /// Record that the running runtime now holds this window's model.
    pub fn mark_model_applied(&self, home: &Path, agent: &str) {
        self.applied().model = runtime_start(home, agent);
    }

    /// Record that the running runtime now holds this window's effort.
    pub fn mark_effort_applied(&self, home: &Path, agent: &str) {
        self.applied().effort = runtime_start(home, agent);
    }

    /// What of the choice the runtime running as `now` does not hold:
    /// `(model, effort)`.
    fn stale(&self, now: Option<&str>) -> (bool, bool) {
        let Some(now) = now else {
            return (false, false); // not running: nothing to send to
        };
        let a = self.applied();
        (
            self.model_ref.is_some() && a.model.as_deref() != Some(now),
            self.effort.is_some() && a.effort.as_deref() != Some(now),
        )
    }

    /// Before a turn: what to resend because the runtime restarted since it
    /// was sent. Only a file read here; the dials run on the turn's stream
    /// thread ([`Reapply::run`]) so a slow runtime never freezes the window,
    /// and each half is marked sent there, only when its dial succeeded.
    pub fn take_reapply(&mut self, home: &Path, agent: &str) -> Option<Reapply> {
        let now = runtime_start(home, agent)?;
        let (model, effort) = self.stale(Some(&now));
        (model || effort).then(|| Reapply {
            model: model.then(|| self.model_ref.clone()).flatten(),
            effort: effort.then_some(self.effort).flatten(),
            id: self.id.clone(),
            runtime: now,
            applied: Arc::clone(&self.applied),
        })
    }
}

/// Choices to resend to a restarted runtime before this window's next turn.
#[derive(Debug)]
pub struct Reapply {
    id: String,
    model: Option<String>,
    effort: Option<mur_common::llm::Effort>,
    /// The runtime start the resend is aimed at.
    runtime: String,
    applied: Arc<Mutex<Applied>>,
}

impl Reapply {
    /// Resend; `Some(note)` for the transcript when a resend failed, so the
    /// user knows this turn runs on the agent's own setting. A failed half
    /// stays unmarked and is tried again before the next turn.
    pub fn run(&self, home: &Path, agent: &str) -> Option<String> {
        self.run_with(|method, params| dial(home, agent, method, params).map(|_| ()))
    }

    fn run_with(&self, mut send: impl FnMut(&str, Value) -> Result<()>) -> Option<String> {
        let mut failed = Vec::new();
        if let Some(m) = &self.model {
            let params = json!({ "model_ref": m, SESSION_PARAM: self.id });
            match send("model/set", params) {
                Ok(()) => self.mark(|a| a.model = Some(self.runtime.clone())),
                Err(e) => failed.push(format!("model {m}: {e:#}")),
            }
        }
        if let Some(e) = self.effort {
            let params = json!({ "level": e.as_str(), SESSION_PARAM: self.id });
            match send("effort/set", params) {
                Ok(()) => self.mark(|a| a.effort = Some(self.runtime.clone())),
                Err(err) => failed.push(format!("effort {}: {err:#}", e.as_str())),
            }
        }
        (!failed.is_empty()).then(|| {
            format!(
                "agent restarted; couldn't restore this window's {} — this turn uses the agent's (retrying next turn)",
                failed.join(", ")
            )
        })
    }

    fn mark(&self, f: impl FnOnce(&mut Applied)) {
        f(&mut self.applied.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

/// `--save`: make `params` (no session id) the running runtime's agent-wide
/// default too, so windows without their own choice — and new ones — use it
/// now rather than after a restart. `Ok(false)` when no runtime is running:
/// the saved profile is what the next start reads.
pub fn push_agent_default(home: &Path, agent: &str, method: &str, params: Value) -> Result<bool> {
    if runtime_start(home, agent).is_none() {
        return Ok(false);
    }
    dial(home, agent, method, params).map(|_| true)
}

/// The suffix for a `--save` reply after also pushing the saved value to the
/// running runtime ([`push_agent_default`]); off the UI thread.
pub(super) async fn save_note(app: &super::app::App, method: &str, params: Value) -> String {
    let (h, ag, m) = (app.home.clone(), app.agent.clone(), method.to_string());
    let res = tokio::task::spawn_blocking(move || push_agent_default(&h, &ag, &m, params)).await;
    match res {
        Ok(Ok(true)) => {
            " (the running agent's default too; other windows' own choices stay)".into()
        }
        Ok(Ok(false)) => " (the agent's default from its next start)".into(),
        Ok(Err(e)) => {
            format!(" — but the running agent kept its old default until restart ({e:#})")
        }
        Err(e) => format!(" — but updating the running agent failed ({e})"),
    }
}

fn dial(home: &Path, agent: &str, method: &str, params: Value) -> Result<Value> {
    dial_method(home, agent, method, params, DialMode::RequireRunning)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_common::llm::Effort;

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
    fn stale_only_when_something_was_chosen_and_the_runtime_changed() {
        let mut c = SessionChoice::default();
        assert_eq!(c.stale(Some("1@t")), (false, false), "nothing chosen");
        c.model_ref = Some("fast".into());
        assert_eq!(c.stale(Some("1@t")), (true, false), "never sent");
        c.applied().model = Some("1@t".into());
        assert_eq!(c.stale(Some("1@t")), (false, false), "same runtime");
        assert_eq!(c.stale(Some("2@u")), (true, false), "restarted");
        assert_eq!(c.stale(None), (false, false), "not running");
    }

    /// Review finding: after a restart, setting only `/model` again marked
    /// the whole choice applied and the effort was never resent.
    #[test]
    fn re_setting_one_half_after_a_restart_still_resends_the_other() {
        let c = SessionChoice {
            model_ref: Some("fast".into()),
            effort: Some(Effort::Low),
            ..Default::default()
        };
        {
            let mut a = c.applied();
            a.model = Some("1@t".into());
            a.effort = Some("1@t".into());
        }
        // Runtime restarted as 2@u; the user runs `/model` only.
        c.applied().model = Some("2@u".into());
        assert_eq!(c.stale(Some("2@u")), (false, true));
    }

    fn reapply(c: &SessionChoice, now: &str) -> Reapply {
        let (m, e) = c.stale(Some(now));
        Reapply {
            id: c.id.clone(),
            model: m.then(|| c.model_ref.clone()).flatten(),
            effort: e.then_some(c.effort).flatten(),
            runtime: now.into(),
            applied: Arc::clone(&c.applied),
        }
    }

    /// Review finding: the choice was marked applied before the resend ran,
    /// so one failure meant every later turn silently ran without it.
    #[test]
    fn a_failed_resend_is_retried_and_a_successful_one_is_not() {
        let c = SessionChoice {
            model_ref: Some("fast".into()),
            effort: Some(Effort::Low),
            ..Default::default()
        };

        let note = reapply(&c, "2@u").run_with(|method, _| {
            if method == "model/set" {
                anyhow::bail!("socket closed")
            }
            Ok(())
        });
        assert!(note.unwrap().contains("model fast"));
        assert_eq!(
            c.stale(Some("2@u")),
            (true, false),
            "model retried, effort done"
        );

        let mut sent = Vec::new();
        let note = reapply(&c, "2@u").run_with(|method, params| {
            sent.push((method.to_string(), params));
            Ok(())
        });
        assert!(note.is_none());
        assert_eq!(sent.len(), 1, "only the failed half is resent");
        assert_eq!(sent[0].0, "model/set");
        assert_eq!(sent[0].1[SESSION_PARAM], json!(c.id));
        assert_eq!(c.stale(Some("2@u")), (false, false));
    }
}
