//! This window's own `/model` and `/effort`.
//!
//! Every murmur window of one agent dials the same runtime, so a choice the
//! runtime held agent-wide changed every window at once. Each window now
//! carries a random `session_id` on `model/set`, `effort/set` and every
//! `message/send`; the runtime keys the choice by it, so it applies to this
//! window's turns only.
//!
//! The runtime holds those choices in memory, and three things can make it
//! hold something other than what this window shows:
//!
//! - it restarted. Seen here before each turn — the runtime's start
//!   (`running.lock` pid + `started_at`) differs from the one the choices
//!   were sent to — and the choices are sent again first.
//! - it evicted this window's entry to make room for others.
//! - a resend of an older choice landed after a newer one.
//!
//! The last two are invisible from here, so every turn also states what
//! this window expects ([`EXPECT_PARAM`]). A runtime that holds something
//! else refuses the turn before it starts; [`TurnSync`] then sends the whole
//! choice again and replays the turn. A turn never runs on a setting the
//! window is not showing without a note saying so.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use mur_common::llm::Effort;
use mur_common::session_choice::{
    CLEAR_LEVEL, EXPECT_EFFORT, EXPECT_MODEL, EXPECT_PARAM, MISMATCH_MARKER, SCOPE_KEY,
    SCOPE_SESSION, SESSION_PARAM,
};
use serde_json::{Value, json};

use crate::a2a_dial::{DialMode, dial_method};

/// Which runtime start (`pid@started_at`) holds each half of the choice.
/// Tracked per half: a restart followed by a fresh `/model` must still
/// resend the `/effort`, and the other way round.
#[derive(Debug, Default)]
struct Applied {
    model: Option<String>,
    effort: Option<String>,
    /// Bumped whenever the window's choice changes. A [`TurnSync`] built
    /// before the change must not resend its older snapshot — it would put a
    /// cleared (or replaced) choice back on the runtime.
    generation: u64,
}

/// One window's choices, plus which runtime start last received them.
#[derive(Debug, Clone)]
pub struct SessionChoice {
    pub id: String,
    pub model_ref: Option<String>,
    pub effort: Option<mur_common::llm::Effort>,
    /// The runtime start (`pid@started_at`) that answered this window's
    /// `/effort` with `scope: session`. A clear is only safe to send to that
    /// same start: a runtime that restarted — possibly as an older build —
    /// may predate sessions and clear the whole agent's effort.
    pub effort_scoped_at: Option<String>,
    /// Shared with in-flight [`TurnSync`]s, which record a resend only once
    /// it succeeded — a failed one is retried on the next turn.
    applied: Arc<Mutex<Applied>>,
    /// Held across a resend's generation check and its dials, and across a
    /// clear's generation bump and its dial, so the two never interleave.
    /// Separate from `applied` so the UI thread never waits on a dial.
    sync: Arc<Mutex<()>>,
}

impl Default for SessionChoice {
    fn default() -> Self {
        Self {
            id: format!("murmur-{}", uuid::Uuid::now_v7()),
            model_ref: None,
            effort: None,
            effort_scoped_at: None,
            applied: Arc::default(),
            sync: Arc::default(),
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

    /// `model/set` params that drop this window's choice.
    pub fn clear_model_params(&self) -> Value {
        json!({ "model_ref": null, SESSION_PARAM: self.id })
    }

    /// `effort/set` params that drop this window's choice. Sends
    /// [`CLEAR_LEVEL`] (`"default"`), never null: a runtime that predates
    /// sessions reads a null level as an agent-wide clear, but rejects
    /// `"default"` as an unknown level.
    pub fn clear_effort_params(&self) -> Value {
        json!({ "level": CLEAR_LEVEL, SESSION_PARAM: self.id })
    }

    /// What a clear's dial runs under, movable to a blocking thread: see
    /// [`ClearGuard::exclusive`].
    pub fn clear_guard(&self) -> ClearGuard {
        ClearGuard {
            applied: Arc::clone(&self.applied),
            sync: Arc::clone(&self.sync),
        }
    }

    /// Back to the agent's model: the runtime no longer holds one for us.
    pub fn clear_model(&mut self) {
        self.model_ref = None;
        let mut a = self.applied();
        a.model = None;
        a.generation += 1;
    }

    /// Back to the agent's effort.
    pub fn clear_effort(&mut self) {
        self.effort = None;
        self.effort_scoped_at = None;
        let mut a = self.applied();
        a.effort = None;
        a.generation += 1;
    }

    /// Ready a turn's `message/send` params — tag them with this window's
    /// session and what it expects the runtime to hold for it — and hand
    /// back what keeps that true while the turn is sent. Only a file read
    /// here; the dials run on the turn's stream thread ([`TurnSync::run`]) so
    /// a slow runtime never freezes the window.
    pub fn prepare(&self, home: &Path, agent: &str, params: &mut Value) -> TurnSync {
        self.tag(params);
        if let Some(o) = params.as_object_mut() {
            o.insert(EXPECT_PARAM.to_string(), self.expectation());
        }
        self.turn_sync(runtime_start(home, agent))
    }

    /// What this window believes the runtime holds for it.
    fn expectation(&self) -> Value {
        json!({
            EXPECT_MODEL: self.model_ref,
            EXPECT_EFFORT: self.effort.map(|e| e.as_str()),
        })
    }

    #[cfg(test)]
    pub(super) fn prepare_for_test(&self, runtime: Option<&str>) -> TurnSync {
        self.turn_sync(runtime.map(str::to_string))
    }

    fn turn_sync(&self, runtime: Option<String>) -> TurnSync {
        TurnSync {
            id: self.id.clone(),
            model: self.model_ref.clone(),
            effort: self.effort,
            stale: self.stale(runtime.as_deref()),
            generation: self.applied().generation,
            runtime,
            applied: Arc::clone(&self.applied),
            sync: Arc::clone(&self.sync),
        }
    }

    /// The runtime start a `model/set` / `effort/set` is about to be sent
    /// to. Read BEFORE the dial: read after, a runtime that restarted in
    /// between would be recorded as holding a choice only its predecessor got.
    pub fn runtime_now(home: &Path, agent: &str) -> Option<String> {
        runtime_start(home, agent)
    }

    /// Whether the runtime running as `now` was sent this window's effort
    /// (by `/effort` or a resend) — and so may still hold it.
    pub fn effort_held_by(&self, now: &str) -> bool {
        self.applied().effort.as_deref() == Some(now)
    }

    /// Whether the runtime running as `now` was sent this window's model.
    pub fn model_held_by(&self, now: &str) -> bool {
        self.applied().model.as_deref() == Some(now)
    }

    /// Record that the runtime running as `at` holds this window's model.
    pub fn mark_model_applied(&self, at: Option<String>) {
        let mut a = self.applied();
        a.model = at;
        a.generation += 1;
    }

    /// Record that the runtime running as `at` holds this window's effort.
    pub fn mark_effort_applied(&self, at: Option<String>) {
        let mut a = self.applied();
        a.effort = at;
        a.generation += 1;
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
}

/// Serializes a clear against in-flight resends.
#[derive(Debug, Clone)]
pub struct ClearGuard {
    applied: Arc<Mutex<Applied>>,
    sync: Arc<Mutex<()>>,
}

impl ClearGuard {
    /// Run `dial` with no resend in flight, after outdating every turn
    /// readied so far: a resend either finished before this began, or runs
    /// after it and sees a newer generation — never between.
    pub fn exclusive<T>(&self, dial: impl FnOnce() -> T) -> T {
        let _held = self.sync.lock().unwrap_or_else(|e| e.into_inner());
        self.applied
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation += 1;
        dial()
    }
}

/// One turn's view of this window's choice, and the means to put it back on
/// the runtime when the runtime does not hold it.
#[derive(Debug)]
pub struct TurnSync {
    id: String,
    model: Option<String>,
    effort: Option<Effort>,
    /// `(model, effort)`: halves a restarted runtime has not been sent.
    stale: (bool, bool),
    /// The runtime start this turn is aimed at; `None` when none is running.
    runtime: Option<String>,
    /// [`Applied::generation`] when this snapshot was taken.
    generation: u64,
    applied: Arc<Mutex<Applied>>,
    sync: Arc<Mutex<()>>,
}

impl TurnSync {
    /// Send the turn with `dial_turn`. `note` receives a transcript line
    /// when this window's choice could not be put on the runtime, so the
    /// user knows the turn ran without it.
    pub fn run(
        &self,
        home: &Path,
        agent: &str,
        params: Value,
        dial_turn: impl FnMut(Value) -> Result<Value>,
        note: impl FnMut(String),
    ) -> Result<Value> {
        let send = |method: &str, p: Value| dial(home, agent, method, p).map(|_| ());
        self.run_with(params, send, dial_turn, note)
    }

    pub(super) fn run_with(
        &self,
        mut params: Value,
        mut send: impl FnMut(&str, Value) -> Result<()>,
        mut dial_turn: impl FnMut(Value) -> Result<Value>,
        mut note: impl FnMut(String),
    ) -> Result<Value> {
        // A restarted runtime forgot the choice: restore it before the turn.
        let (model, effort) = self.stale;
        if let Some(n) = self.resend(model, effort, &mut send) {
            note(n);
            unexpect(&mut params);
        }
        match dial_turn(params.clone()) {
            // The runtime refused before starting the turn: it holds
            // something else for this window (evicted, or an older resend
            // landed last). Send the whole choice — clears included — and
            // replay under the same task id, which the refusal never
            // registered.
            Err(e) if is_mismatch(&e) => {
                if let Some(n) = self.resend(true, true, &mut send) {
                    note(n);
                    unexpect(&mut params);
                }
                match dial_turn(params.clone()) {
                    // Still not held (evicted again at once: more windows
                    // in use than the runtime remembers). Say so and run.
                    Err(e) if is_mismatch(&e) => {
                        note(format!(
                            "the agent isn't holding this window's /model and /effort — this turn runs without them ({e:#})"
                        ));
                        unexpect(&mut params);
                        dial_turn(params)
                    }
                    other => other,
                }
            }
            other => other,
        }
    }

    /// Send the named halves; `Some(note)` when one failed. A half is
    /// recorded as held only once its dial succeeded; a failed one is left
    /// unrecorded so the next turn sends it again.
    fn resend(
        &self,
        model: bool,
        effort: bool,
        send: &mut impl FnMut(&str, Value) -> Result<()>,
    ) -> Option<String> {
        if !(model || effort) {
            return None;
        }
        // Check and send as one step against a clear ([`ClearGuard`]).
        let _held = self.sync.lock().unwrap_or_else(|e| e.into_inner());
        // The window's choice changed after this turn was readied (a
        // `/model --clear` while it waited, say): this snapshot is older
        // than what the window shows, so sending it would undo the change.
        if self
            .applied
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
            != self.generation
        {
            return Some(
                "this window's /model or /effort changed while the turn was being sent — it runs on what the agent holds now".into(),
            );
        }
        let mut failed = Vec::new();
        if model {
            let params = json!({ "model_ref": self.model, SESSION_PARAM: self.id });
            let ok = match send("model/set", params) {
                Ok(()) => true,
                Err(e) => {
                    let what = self.model.as_deref().unwrap_or("(the agent's)");
                    failed.push(format!("model {what}: {e:#}"));
                    false
                }
            };
            let held = (ok && self.model.is_some()).then(|| self.runtime.clone());
            self.mark(|a| a.model = held.flatten());
        }
        if effort {
            let level = self.effort.map(|e| e.as_str());
            let params = json!({ "level": level, SESSION_PARAM: self.id });
            let ok = match send("effort/set", params) {
                Ok(()) => true,
                Err(e) => {
                    let what = level.unwrap_or("(the agent's)");
                    failed.push(format!("effort {what}: {e:#}"));
                    false
                }
            };
            let held = (ok && self.effort.is_some()).then(|| self.runtime.clone());
            self.mark(|a| a.effort = held.flatten());
        }
        (!failed.is_empty()).then(|| {
            format!(
                "couldn't put this window's {} on the agent — this turn runs without it (retrying next turn)",
                failed.join(", ")
            )
        })
    }

    fn mark(&self, f: impl FnOnce(&mut Applied)) {
        f(&mut self.applied.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

fn is_mismatch(e: &anyhow::Error) -> bool {
    format!("{e:#}").contains(MISMATCH_MARKER)
}

/// Drop the expectation: the choice could not be put on the runtime, the
/// user was told, and the turn should run rather than be refused again.
fn unexpect(params: &mut Value) {
    if let Some(o) = params.as_object_mut() {
        o.remove(EXPECT_PARAM);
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

/// Where a `/model` or `/effort` this window just sent actually landed, for
/// the line that reports it. A runtime that predates sessions — upgraded on
/// disk but not restarted — ignores the session id and switches the whole
/// agent; its reply carries no session scope, and saying "this window" then
/// would hide that every other window changed too.
pub(super) fn applied_where(reply: &Value, agent: &str) -> String {
    if reply.get(SCOPE_KEY).and_then(Value::as_str) == Some(SCOPE_SESSION) {
        return "this window, effective next turn".into();
    }
    format!(
        "EVERY window of this agent, effective next turn — the running agent predates \
         per-window switching; `mur agent restart {agent}` to get it"
    )
}

/// Dial only a runtime that is already running.
pub(super) fn dial_running(home: &Path, agent: &str, method: &str, params: Value) -> Result<Value> {
    dial(home, agent, method, params)
}

fn dial(home: &Path, agent: &str, method: &str, params: Value) -> Result<Value> {
    dial_method(home, agent, method, params, DialMode::RequireRunning)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review finding: a runtime that ignores the session id switched the
    /// whole agent while murmur still printed "this window".
    #[test]
    fn a_reply_without_session_scope_is_reported_as_agent_wide() {
        let here = applied_where(&json!({ SCOPE_KEY: SCOPE_SESSION }), "coder");
        assert!(here.starts_with("this window"), "{here}");
        let agent_wide = json!({ SCOPE_KEY: mur_common::session_choice::SCOPE_AGENT });
        for reply in [json!({ "model_ref": "fast" }), agent_wide, Value::Null] {
            let all = applied_where(&reply, "coder");
            assert!(all.starts_with("EVERY window"), "{reply}: {all}");
            assert!(all.contains("mur agent restart coder"), "{all}");
        }
    }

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

    #[test]
    fn clearing_a_half_forgets_it_and_its_applied_marker() {
        let mut c = both();
        c.effort_scoped_at = Some("1@t".into());
        c.applied().model = Some("1@t".into());
        c.applied().effort = Some("1@t".into());
        c.clear_model();
        assert_eq!(c.model_ref, None);
        assert_eq!(c.applied().model, None);
        assert_eq!(c.effort, Some(Effort::Low), "the other half stays");
        c.clear_effort();
        assert_eq!(c.effort, None);
        assert_eq!(c.effort_scoped_at, None);
        assert_eq!(c.applied().effort, None);
        assert_eq!(c.stale(Some("1@t")), (false, false), "nothing to resend");
    }

    #[test]
    fn clear_params_carry_each_halfs_clear_value_and_the_session_id() {
        let c = SessionChoice::default();
        assert_eq!(
            c.clear_model_params(),
            json!({ "model_ref": null, SESSION_PARAM: c.id })
        );
        assert_eq!(
            c.clear_effort_params(),
            json!({ "level": CLEAR_LEVEL, SESSION_PARAM: c.id })
        );
    }

    type Sent = std::cell::RefCell<Vec<(String, Value)>>;

    fn both() -> SessionChoice {
        SessionChoice {
            model_ref: Some("fast".into()),
            effort: Some(Effort::Low),
            ..Default::default()
        }
    }

    fn turn_params(c: &SessionChoice) -> Value {
        let mut p = json!({"message": {}});
        c.tag(&mut p);
        p[EXPECT_PARAM] = c.expectation();
        p
    }

    fn mismatch() -> anyhow::Error {
        anyhow::anyhow!("agent 'a' returned error: {{\"message\":\"{MISMATCH_MARKER}: x\"}}")
    }

    #[test]
    fn a_turn_states_what_the_window_expects() {
        let c = SessionChoice {
            model_ref: Some("fast".into()),
            ..Default::default()
        };
        let p = turn_params(&c);
        assert_eq!(p[EXPECT_PARAM][EXPECT_MODEL], json!("fast"));
        assert_eq!(p[EXPECT_PARAM][EXPECT_EFFORT], Value::Null);
    }

    /// Review finding: the choice was marked applied before the resend ran,
    /// so one failure meant every later turn silently ran without it.
    #[test]
    fn a_failed_resend_is_retried_and_a_successful_one_is_not() {
        let c = both();
        let turns: Sent = Default::default();
        let notes = std::cell::RefCell::new(Vec::new());
        let dial_turn = |p: Value| {
            turns.borrow_mut().push(("message/send".into(), p));
            Ok(Value::Null)
        };

        let send = |method: &str, _: Value| match method {
            "model/set" => anyhow::bail!("socket closed"),
            _ => Ok(()),
        };
        let sync = c.turn_sync(Some("2@u".into()));
        let p = turn_params(&c);
        sync.run_with(p, send, dial_turn, |n| notes.borrow_mut().push(n))
            .unwrap();
        assert!(notes.borrow()[0].contains("model fast"));
        assert!(
            turns.borrow()[0].1.get(EXPECT_PARAM).is_none(),
            "told the user, so the turn must run rather than be refused"
        );
        assert_eq!(
            c.stale(Some("2@u")),
            (true, false),
            "model retried, effort done"
        );

        let sent: Sent = Default::default();
        let send = |method: &str, p: Value| {
            sent.borrow_mut().push((method.to_string(), p));
            Ok(())
        };
        let sync = c.turn_sync(Some("2@u".into()));
        sync.run_with(turn_params(&c), send, dial_turn, |n| {
            notes.borrow_mut().push(n)
        })
        .unwrap();
        assert_eq!(notes.borrow().len(), 1, "no new note");
        assert_eq!(sent.borrow().len(), 1, "only the failed half is resent");
        assert_eq!(sent.borrow()[0].0, "model/set");
        assert_eq!(sent.borrow()[0].1[SESSION_PARAM], json!(c.id));
        assert!(turns.borrow()[1].1.get(EXPECT_PARAM).is_some());
        assert_eq!(c.stale(Some("2@u")), (false, false));
    }

    /// Review finding: an evicted window, or one whose older resend landed
    /// after a newer choice, ran on a setting its menu did not show. The
    /// runtime now refuses such a turn; the whole choice is sent again and
    /// the turn replayed.
    #[test]
    fn a_refused_turn_resends_the_whole_choice_and_replays() {
        let c = SessionChoice {
            effort: Some(Effort::High),
            ..Default::default()
        };
        c.applied().effort = Some("1@t".into()); // believed held: nothing stale
        let sent: Sent = Default::default();
        let send = |method: &str, p: Value| {
            sent.borrow_mut().push((method.to_string(), p));
            Ok(())
        };
        let mut calls = 0;
        let dial_turn = |p: Value| {
            calls += 1;
            if calls == 1 {
                return Err(mismatch());
            }
            Ok(p)
        };
        let mut notes = Vec::new();
        let sync = c.turn_sync(Some("1@t".into()));
        let replayed = sync
            .run_with(turn_params(&c), send, dial_turn, |n| notes.push(n))
            .unwrap();

        assert!(notes.is_empty(), "healed: nothing to tell the user");
        assert!(replayed.get(EXPECT_PARAM).is_some(), "replay still checks");
        let sent = sent.borrow();
        assert_eq!(sent.len(), 2);
        // The half this window did not choose is cleared, not skipped: the
        // runtime may hold a stale value for it.
        assert_eq!(sent[0].0, "model/set");
        assert_eq!(sent[0].1["model_ref"], Value::Null);
        assert_eq!(sent[1].0, "effort/set");
        assert_eq!(sent[1].1["level"], json!("high"));
    }

    #[test]
    fn a_refusal_that_cannot_be_healed_runs_the_turn_with_a_note() {
        let c = both();
        {
            let mut a = c.applied();
            a.model = Some("1@t".into());
            a.effort = Some("1@t".into());
        }
        let send = |_: &str, _: Value| anyhow::bail!("socket closed");
        let mut calls = 0;
        let dial_turn = |p: Value| {
            calls += 1;
            if p.get(EXPECT_PARAM).is_some() {
                return Err(mismatch());
            }
            Ok(p)
        };
        let mut notes = Vec::new();
        let sync = c.turn_sync(Some("1@t".into()));
        sync.run_with(turn_params(&c), send, dial_turn, |n| notes.push(n))
            .unwrap();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("runs without it"));
        assert_eq!(calls, 2);
        assert_eq!(c.stale(Some("1@t")), (true, true), "both retried next");
    }

    #[test]
    fn a_choice_the_runtime_keeps_dropping_runs_the_turn_with_a_note() {
        let c = both();
        let send = |_: &str, _: Value| Ok(());
        let mut calls = 0;
        let dial_turn = |p: Value| {
            calls += 1;
            if p.get(EXPECT_PARAM).is_some() {
                return Err(mismatch());
            }
            Ok(p)
        };
        let mut notes = Vec::new();
        let sync = c.turn_sync(Some("1@t".into()));
        sync.run_with(turn_params(&c), send, dial_turn, |n| notes.push(n))
            .unwrap();
        assert_eq!(calls, 3, "sent, replayed, then run without the check");
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("runs without them"));
    }

    #[test]
    fn any_other_turn_error_is_passed_through_untouched() {
        let c = both();
        let send = |_: &str, _: Value| -> Result<()> { panic!("nothing to resend") };
        let mut calls = 0;
        let dial_turn = |_: Value| -> Result<Value> {
            calls += 1;
            anyhow::bail!("socket closed")
        };
        let sync = c.turn_sync(None);
        let err = sync
            .run_with(turn_params(&c), send, dial_turn, |_| {})
            .unwrap_err();
        assert_eq!(err.to_string(), "socket closed");
        assert_eq!(calls, 1);
    }

    /// Review finding: a turn readied before `/model --clear` must not put
    /// the cleared model back when the runtime refuses it as a mismatch.
    #[test]
    fn a_turn_readied_before_a_clear_does_not_resend_the_old_choice() {
        let mut c = both();
        c.applied().model = Some("1@t".into());
        c.applied().effort = Some("1@t".into());
        let sync = c.turn_sync(Some("1@t".into()));
        let p = turn_params(&c);
        c.clear_model();

        let sent: Sent = Default::default();
        let turns = std::cell::Cell::new(0);
        let dial_turn = |p: Value| {
            turns.set(turns.get() + 1);
            if p.get(EXPECT_PARAM).is_some() {
                Err(mismatch())
            } else {
                Ok(Value::Null)
            }
        };
        let send = |m: &str, p: Value| {
            sent.borrow_mut().push((m.into(), p));
            Ok(())
        };
        let mut notes = Vec::new();
        sync.run_with(p, send, dial_turn, |n| notes.push(n))
            .unwrap();
        assert!(
            sent.borrow().is_empty(),
            "nothing resent: {:?}",
            sent.borrow()
        );
        assert_eq!(
            turns.get(),
            2,
            "refused once, then run without the expectation"
        );
        assert!(notes[0].contains("changed while the turn"), "{notes:?}");
        assert_eq!(c.applied().model, None, "the clear stays recorded");
    }

    #[test]
    fn a_turn_readied_after_the_change_still_resends() {
        let mut c = both();
        c.clear_model();
        let sync = c.turn_sync(Some("2@u".into()));
        let sent: Sent = Default::default();
        let send = |m: &str, p: Value| {
            sent.borrow_mut().push((m.into(), p));
            Ok(())
        };
        sync.run_with(turn_params(&c), send, |_| Ok(Value::Null), |_| {})
            .unwrap();
        assert_eq!(sent.borrow().len(), 1, "the effort half is resent");
        assert_eq!(sent.borrow()[0].0, "effort/set");
    }
}
