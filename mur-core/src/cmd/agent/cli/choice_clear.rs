//! `/model --clear` and `/effort --clear`: put this window back on the
//! agent's own model / effort.
//!
//! The runtime already drops a session's choice on a session-tagged null
//! (`model/set {model_ref: null}`, `effort/set {level: null}`); this is the
//! typed command and the client-side reset of [`SessionChoice`].
//!
//! One trap is blocked here rather than in the runtime. A runtime that
//! predates sessions ignores the session id, so `effort/set {level: null}`
//! clears the *whole agent's* effort — the profile value loaded at boot
//! included — until a restart. The clear is therefore only sent once this
//! window's own earlier `/effort` was answered with `scope: session`.
//! (`model/set` null is harmless there: it is rejected as a missing field.)

use mur_common::session_choice::{SCOPE_KEY, SCOPE_SESSION};
use serde_json::Value;

use super::app::App;
use super::model_cmd;
use super::session_choice::{SessionChoice, dial_running};

const ALREADY_DEFAULT: &str = "already on the agent's default";

/// The reply says the runtime held the choice for this window alone.
pub(super) fn is_session_scoped(reply: &Value) -> bool {
    reply.get(SCOPE_KEY).and_then(Value::as_str) == Some(SCOPE_SESSION)
}

/// What `--clear` may not be combined with, as the error to show.
pub(super) fn bad_combo(cmd: &str, arg: Option<&str>, save: bool) -> Option<String> {
    if save {
        return Some(format!(
            "/{cmd} --clear can't be combined with --save — to reset the agent's saved default use `mur agent {} <agent> --clear`",
            if cmd == "effort" { "effort" } else { "model" }
        ));
    }
    arg.map(|a| format!("/{cmd} --clear takes no argument (got {a})"))
}

pub(super) async fn clear_model(app: &mut App, arg: Option<String>, save: bool) {
    if let Some(e) = bad_combo("model", arg.as_deref(), save) {
        app.push_error(e);
        return;
    }
    if app.choice.model_ref.is_none() {
        app.push_system(ALREADY_DEFAULT);
        return;
    }
    let params = app.choice.clear_model_params();
    match send(app, "model/set", params).await {
        Sent::Held(reply) if !is_session_scoped(&reply) => {
            app.push_system(format!(
                "couldn't clear: the running agent predates per-window switching — `mur agent restart {}`",
                app.agent
            ));
        }
        Sent::Held(_) | Sent::NotRunning => {
            app.choice.clear_model();
            let def = model_cmd::current_model_ref(&app.home, &app.agent)
                .unwrap_or_else(|| "unset".into());
            app.push_system(format!("model → agent default ({def}, this window)"));
        }
        Sent::Failed(e) => app.push_system(format!("couldn't clear this window's model ({e})")),
    }
}

pub(super) async fn clear_effort(app: &mut App, arg: Option<String>, save: bool) {
    if let Some(e) = bad_combo("effort", arg.as_deref(), save) {
        app.push_error(e);
        return;
    }
    if app.choice.effort.is_none() {
        app.push_system(ALREADY_DEFAULT);
        return;
    }
    if !app.choice.effort_scoped {
        app.push_error(format!(
            "won't clear: the running agent predates per-window switching, so this would clear EVERY window's effort and the profile's until restart — `mur agent restart {}` first",
            app.agent
        ));
        return;
    }
    let params = app.choice.clear_effort_params();
    match send(app, "effort/set", params).await {
        Sent::Held(reply) if !is_session_scoped(&reply) => app.push_error(format!(
            "the running agent cleared effort agent-wide, not just here — `mur agent restart {}` to restore its profile value",
            app.agent
        )),
        Sent::Held(_) | Sent::NotRunning => {
            app.choice.clear_effort();
            let def = model_cmd::current_effort(&app.home, &app.agent)
                .map_or("unset".to_string(), |e| e.as_str().to_string());
            app.push_system(format!("effort → agent default ({def}, this window)"));
        }
        Sent::Failed(e) => app.push_system(format!("couldn't clear this window's effort ({e})")),
    }
}

enum Sent {
    Held(Value),
    /// No runtime running: it holds nothing for this window, so a local
    /// reset is the whole clear.
    NotRunning,
    Failed(String),
}

async fn send(app: &App, method: &'static str, params: Value) -> Sent {
    if SessionChoice::runtime_now(&app.home, &app.agent).is_none() {
        return Sent::NotRunning;
    }
    let (h, ag) = (app.home.clone(), app.agent.clone());
    match tokio::task::spawn_blocking(move || dial_running(&h, &ag, method, params)).await {
        Ok(Ok(reply)) => Sent::Held(reply),
        Ok(Err(e)) => Sent::Failed(format!("{e:#}")),
        Err(e) => Sent::Failed(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_session_scope_reply_counts_as_per_window() {
        assert!(is_session_scoped(&json!({ SCOPE_KEY: SCOPE_SESSION })));
        assert!(!is_session_scoped(&json!({ SCOPE_KEY: "agent" })));
        assert!(!is_session_scoped(&json!({ "level": null })));
        assert!(!is_session_scoped(&Value::Null));
    }

    #[test]
    fn clear_refuses_save_and_a_name() {
        assert!(bad_combo("model", None, false).is_none());
        let save = bad_combo("effort", None, true).unwrap();
        assert!(save.contains("mur agent effort <agent> --clear"), "{save}");
        assert!(
            bad_combo("model", Some("fast"), false)
                .unwrap()
                .contains("fast")
        );
    }
}
