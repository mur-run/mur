//! `/model --clear` and `/effort --clear`: put this window back on the
//! agent's own model / effort.
//!
//! The runtime drops a session's choice on a session-tagged clear — but the
//! two halves send different values on purpose: `model/set {model_ref: null}`
//! and `effort/set {level: "default"}`. Effort must NOT send null: a runtime
//! that predates sessions reads a null level as an agent-wide clear, while
//! `"default"` is not a valid level there and is rejected instead. This is
//! the typed command and the client-side reset of [`SessionChoice`].
//!
//! Order of checks ([`plan`]):
//!
//! 1. Nothing chosen → nothing to do.
//! 2. No runtime running, or the running start was never sent this window's
//!    choice (it restarted since) → it holds nothing for this window, so a
//!    local reset is the whole clear; no dial, no compatibility question.
//! 3. Otherwise the clear is dialed — for effort only when THIS runtime
//!    start answered our `/effort` with `scope: session`. A runtime that
//!    predates sessions ignores the session id, so a null level
//!    would clear the *whole agent's* effort until a restart; a scope seen on
//!    an earlier start says nothing about the one running now.
//!    (`model/set` null is harmless there: rejected as a missing field.)
//!
//! The check in 3 is advice, not the safety: the runtime can be replaced
//! between [`plan`] and the dial. What makes the dial safe is its params —
//! `level: "default"` ([`mur_common::session_choice::CLEAR_LEVEL`]) is
//! rejected by a runtime that predates sessions rather than read as an
//! agent-wide clear. The dial also runs under [`ClearGuard::exclusive`], so
//! no turn resends the old choice across it.

use mur_common::session_choice::{CLEAR_LEVEL, SCOPE_KEY, SCOPE_SESSION};
use serde_json::Value;

use super::app::App;
use super::model_cmd;
use super::session_choice::{ClearGuard, SessionChoice, dial};

const ALREADY_DEFAULT: &str = "already on the agent's default";

/// The reply says the runtime held the choice for this window alone.
pub(super) fn is_session_scoped(reply: &Value) -> bool {
    reply.get(SCOPE_KEY).and_then(Value::as_str) == Some(SCOPE_SESSION)
}

/// What `--clear` may not be combined with, as the error to show.
pub(super) fn bad_combo(cmd: &str, arg: Option<&str>, save: bool) -> Option<String> {
    if save {
        // Effort has `mur agent effort <agent> --clear`; a saved model has
        // no unset command, only a replacement.
        let how = if cmd == "effort" {
            "to reset the agent's saved default use `mur agent effort <agent> --clear`"
        } else {
            "to change the agent's saved default use `/model <name> --save`"
        };
        return Some(format!(
            "/{cmd} --clear can't be combined with --save — {how}"
        ));
    }
    arg.map(|a| format!("/{cmd} --clear takes no argument (got {a})"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Half {
    Model,
    Effort,
}

/// What a clear will do, decided before any dial.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Plan {
    AlreadyDefault,
    /// The running runtime (if any) holds nothing for this window.
    LocalOnly,
    /// Send the session-tagged clear request (`model_ref: null` for a model,
    /// the clear word for an effort) to the runtime running as this start.
    Dial,
    /// Sending would risk clearing every window's effort.
    RefuseUnscoped,
}

pub(super) fn plan(choice: &SessionChoice, half: Half, now: Option<&str>) -> Plan {
    let chosen = match half {
        Half::Model => choice.model_ref.is_some(),
        Half::Effort => choice.effort.is_some(),
    };
    if !chosen {
        return Plan::AlreadyDefault;
    }
    let Some(now) = now else {
        return Plan::LocalOnly;
    };
    match half {
        Half::Model if !choice.model_held_by(now) => Plan::LocalOnly,
        Half::Model => Plan::Dial,
        Half::Effort if !choice.effort_held_by(now) => Plan::LocalOnly,
        Half::Effort if choice.effort_scoped_at.as_deref() == Some(now) => Plan::Dial,
        Half::Effort => Plan::RefuseUnscoped,
    }
}

/// How the dial went.
#[derive(Debug)]
pub(super) enum Sent {
    Held(Value),
    Failed(String),
}

pub(super) async fn clear_model(app: &mut App, arg: Option<String>, save: bool) {
    run(app, Half::Model, arg, save).await
}

pub(super) async fn clear_effort(app: &mut App, arg: Option<String>, save: bool) {
    run(app, Half::Effort, arg, save).await
}

async fn run(app: &mut App, half: Half, arg: Option<String>, save: bool) {
    let cmd = name(half);
    if let Some(e) = bad_combo(cmd, arg.as_deref(), save) {
        app.push_error(e);
        return;
    }
    if plan(&app.choice, half, None) == Plan::AlreadyDefault {
        apply(app, half, Plan::AlreadyDefault, None);
        return;
    }
    let params = match half {
        Half::Model => app.choice.clear_model_params(),
        Half::Effort => app.choice.clear_effort_params(),
    };
    let method = if half == Half::Model {
        "model/set"
    } else {
        "effort/set"
    };
    // Plan AND dial under the resend lock: a resend in flight when the
    // clear began finishes first, so the plan sees what it put on the
    // runtime — a `LocalOnly` decided beside it would let it re-apply the
    // choice this clear drops.
    let (h, ag) = (app.home.clone(), app.agent.clone());
    let snap = app.choice.clone();
    let guard: ClearGuard = app.choice.clear_guard();
    let work = move || {
        guard.exclusive(|| {
            decide(
                &snap,
                half,
                || SessionChoice::runtime_now(&h, &ag),
                || dial(&h, &ag, method, params),
            )
        })
    };
    let (p, sent) = match tokio::task::spawn_blocking(work).await {
        Ok(r) => r,
        Err(e) => (Plan::Dial, Some(Sent::Failed(e.to_string()))),
    };
    apply(app, half, p, sent);
}

/// Plan against the runtime running now and, for [`Plan::Dial`], dial it.
/// Runs inside [`ClearGuard::exclusive`].
pub(super) fn decide(
    choice: &SessionChoice,
    half: Half,
    now: impl FnOnce() -> Option<String>,
    dial: impl FnOnce() -> anyhow::Result<Value>,
) -> (Plan, Option<Sent>) {
    let now = now();
    let p = plan(choice, half, now.as_deref());
    let sent = (p == Plan::Dial).then(|| match dial() {
        Ok(reply) => Sent::Held(reply),
        Err(e) => Sent::Failed(format!("{e:#}")),
    });
    (p, sent)
}

fn name(half: Half) -> &'static str {
    match half {
        Half::Model => "model",
        Half::Effort => "effort",
    }
}

/// Act on the plan and, for [`Plan::Dial`], the dial's outcome.
pub(super) fn apply(app: &mut App, half: Half, plan: Plan, sent: Option<Sent>) {
    let cmd = name(half);
    let restart = format!("`mur agent restart {}`", app.agent);
    match (plan, sent) {
        (Plan::AlreadyDefault, _) => app.push_system(ALREADY_DEFAULT),
        (Plan::RefuseUnscoped, _) => app.push_error(format!(
            "won't clear: the running agent hasn't confirmed per-window effort since it started, so this might clear EVERY window's effort and the profile's until restart — run `/effort <level>` once to re-check, or {restart}"
        )),
        (Plan::Dial, Some(Sent::Held(r))) if !is_session_scoped(&r) => match half {
            Half::Model => app.push_system(format!(
                "couldn't clear: the running agent predates per-window switching — {restart}"
            )),
            Half::Effort => app.push_error(format!(
                "the running agent cleared effort agent-wide, not just here — {restart} to restore its profile value"
            )),
        },
        // A runtime from before this clear word (sessions or not) rejects it
        // as an unknown level: the choice is kept, and only a restart helps.
        // The same for a model: a runtime from before sessions reads
        // `model_ref: null` as a missing field.
        (Plan::Dial, Some(Sent::Failed(e))) if rejects_clear(half, &e) => app.push_error(
            format!("couldn't clear: the running agent predates `/{cmd} --clear` ({e}) — {restart}"),
        ),
        (Plan::Dial, Some(Sent::Failed(e))) => {
            app.push_system(format!("couldn't clear this window's {cmd} ({e})"))
        }
        (Plan::Dial, None) => app.push_system(format!("couldn't clear this window's {cmd}")),
        (Plan::LocalOnly | Plan::Dial, _) => {
            let def = match half {
                Half::Model => {
                    app.choice.clear_model();
                    model_cmd::current_model_ref(&app.home, &app.agent)
                }
                Half::Effort => {
                    app.choice.clear_effort();
                    model_cmd::current_effort(&app.home, &app.agent).map(|e| e.as_str().to_string())
                }
            }
            .unwrap_or_else(|| "unset".into());
            app.push_system(format!("{cmd} → agent default ({def}, this window)"));
        }
    }
}

/// The runtime's `model/set` error for a `model_ref` that is not a string —
/// what a runtime from before sessions answers the model clear.
const MISSING_MODEL_REF: &str = "missing 'model_ref' field";

/// Whether a failed clear is a runtime that doesn't know the clear request:
/// for effort, [`CLEAR_LEVEL`] rejected as an unknown level (the error of
/// `Effort`'s `FromStr`); for a model, a null `model_ref` read as missing.
fn rejects_clear(half: Half, err: &str) -> bool {
    match half {
        Half::Model => err.contains(MISSING_MODEL_REF),
        Half::Effort => err.contains(&format!("'{CLEAR_LEVEL}'")),
    }
}

#[cfg(test)]
#[path = "choice_clear_tests.rs"]
mod tests;
