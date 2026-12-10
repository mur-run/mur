//! A2A method: `effort/set` — change the running agent's reasoning effort for
//! this session, without a restart.
//!
//! Effort is a per-call parameter (`task_runner.rs`), so unlike `model/set`
//! this needs no client reconstruction: store the level and the next turn
//! carries it.
//!
//! Two things this handler deliberately does NOT do.
//!
//! It does not narrow the level to what the model accepts. Narrowing already
//! happens at the wire in each client — `mur_common::llm::supported_effort`'s
//! own doc records the split ("requests state the effort they want and this
//! narrows it"). A second narrowing here would be a second derivation of one
//! rule, which is the duplication this whole design exists to prevent.
//!
//! It does not write `profile.yaml`. The persistent form is
//! `mur agent effort`, and murmur's `/effort --save` calls that.
//!
//! With `session_id` in the params the level is that session's alone
//! ([`SessionOverrides`]), so `/effort` in one murmur window does not change
//! the others. Without one it sets the runner's agent-wide level, as before. A session
//! override that silently persisted would make the two surfaces mean the same
//! thing, and then neither would mean anything.

use std::sync::Arc;

use async_trait::async_trait;
use mur_common::session_choice::{CLEAR_LEVEL, SCOPE_AGENT, SCOPE_KEY, SCOPE_SESSION};
use serde_json::{Value, json};

use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};
use crate::protocol::methods::session_overrides::{SessionOverrides, session_id};
use crate::task_runner::TaskRunner;

pub struct EffortSetHandler {
    runner: Arc<TaskRunner>,
    sessions: Arc<SessionOverrides>,
}

impl EffortSetHandler {
    pub fn new(runner: Arc<TaskRunner>, sessions: Arc<SessionOverrides>) -> Self {
        Self { runner, sessions }
    }
}

/// Pull the level out of the params, or `None` to clear back to the profile
/// value. Split out from [`MethodHandler::handle`] so the argument handling is
/// testable without standing up a runner.
fn parse_level(params: Option<Value>) -> Result<Option<mur_common::llm::Effort>, HandlerError> {
    let params = params.ok_or_else(|| HandlerError::InvalidParams("missing params".into()))?;
    match params.get("level") {
        // Explicit null clears the override.
        None | Some(Value::Null) => Ok(None),
        // The session clear murmur sends; see [`CLEAR_LEVEL`].
        Some(Value::String(raw)) if raw == CLEAR_LEVEL => Ok(None),
        Some(Value::String(raw)) => raw
            .parse::<mur_common::llm::Effort>()
            .map(Some)
            .map_err(HandlerError::InvalidParams),
        Some(other) => Err(HandlerError::InvalidParams(format!(
            "'level' must be a string, got {other}"
        ))),
    }
}

#[async_trait]
impl MethodHandler for EffortSetHandler {
    async fn handle(
        &self,
        params: Option<Value>,
        _ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        let session = params.as_ref().and_then(session_id).map(str::to_string);
        let level = parse_level(params)?;
        if let Some(sid) = session {
            self.sessions.set_effort(&sid, level);
            tracing::info!(
                session = %sid,
                level = level.map(|e| e.as_str()).unwrap_or("<cleared>"),
                "effort/set: session effort changed"
            );
            return Ok(json!({
                "level": level.map(|e| e.as_str()),
                "effective": "next-turn",
                SCOPE_KEY: SCOPE_SESSION,
            }));
        }
        self.runner.set_effort(level);
        tracing::info!(
            level = level.map(|e| e.as_str()).unwrap_or("<cleared>"),
            "effort/set: session effort changed"
        );
        Ok(json!({
            "level": level.map(|e| e.as_str()),
            "effective": "next-turn",
            SCOPE_KEY: SCOPE_AGENT,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_common::llm::Effort;

    #[test]
    fn a_level_string_parses() {
        let p = Some(json!({"level": "xhigh"}));
        assert_eq!(parse_level(p).unwrap(), Some(Effort::Xhigh));
    }

    #[test]
    fn an_explicit_null_clears_the_override() {
        assert_eq!(parse_level(Some(json!({"level": null}))).unwrap(), None);
        assert_eq!(parse_level(Some(json!({}))).unwrap(), None);
    }

    #[test]
    fn the_clear_word_clears_like_null() {
        let p = Some(json!({"level": CLEAR_LEVEL}));
        assert_eq!(parse_level(p).unwrap(), None);
    }

    #[test]
    fn a_typo_is_reported_with_the_valid_set_rather_than_ignored() {
        let err = parse_level(Some(json!({"level": "hgih"}))).unwrap_err();
        let msg = format!("{err:?}");
        assert!(msg.contains("valid:"), "{msg}");
    }

    #[test]
    fn a_non_string_level_is_rejected_not_coerced() {
        assert!(parse_level(Some(json!({"level": 3}))).is_err());
    }

    #[test]
    fn missing_params_entirely_is_an_error() {
        assert!(parse_level(None).is_err());
    }
}
