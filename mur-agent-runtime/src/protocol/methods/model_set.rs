//! A2A method: `model/set` — hot-switch the running agent to another registry
//! model. The live process only: the runtime is sealed off from its own
//! `profile.yaml` (the launch chain denies that write — the profile is the
//! operator's file, see `sandbox::launch_chain`), so persisting the choice is
//! the caller's job. murmur `/model --save` writes the profile and dials
//! this; every caller gets the live switch and `"persisted": false` telling
//! them the disk is theirs.
//! Before this the handler persisted before swapping, and on a sandboxed
//! runtime that write failed every time — no agent ever hot-switched.
//!
//! Registered when boot produced a [`ModelSwitchHandle`]: single-model agents
//! swap the client, chain/routing agents swap the primary and keep the chain.
//! Echo and misconfigured agents surface method-not-found, which murmur
//! reports; nothing is written unless the user asked for `--save`.
//!
//! With `session_id` in the params the switch is that session's alone
//! ([`SessionOverrides`]): murmur sends its window id so `/model` in one
//! window leaves every other window of the agent where it was. Without one
//! the agent-wide client is swapped, as before. `model_ref: null` with a
//! session clears the session's choice. The reply's `scope` names which of
//! the two happened — murmur reads it, see `mur_common::session_choice`.

use std::sync::Arc;

use async_trait::async_trait;
use mur_common::session_choice::{MISSING_MODEL_REF, SCOPE_AGENT, SCOPE_KEY, SCOPE_SESSION};
use serde_json::{Value, json};

use crate::llm::switchable::ModelSwitchHandle;
use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};
use crate::protocol::methods::session_overrides::{SessionOverrides, session_id};

pub struct ModelSetHandler {
    switch: Arc<ModelSwitchHandle>,
    sessions: Arc<SessionOverrides>,
}

impl ModelSetHandler {
    pub fn new(switch: Arc<ModelSwitchHandle>, sessions: Arc<SessionOverrides>) -> Self {
        Self { switch, sessions }
    }
}

#[async_trait]
impl MethodHandler for ModelSetHandler {
    async fn handle(
        &self,
        params: Option<Value>,
        _ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        let params = params.ok_or_else(|| HandlerError::InvalidParams("missing params".into()))?;
        let session = session_id(&params);
        if let Some(sid) = session
            && params.get("model_ref").is_some_and(Value::is_null)
        {
            self.sessions.set_model(sid, None);
            tracing::info!(session = sid, "model/set: session model cleared");
            return Ok(json!({ "model_ref": null, SCOPE_KEY: SCOPE_SESSION, "persisted": false }));
        }
        let model_ref = params
            .get("model_ref")
            .and_then(|v| v.as_str())
            .ok_or_else(|| HandlerError::InvalidParams(MISSING_MODEL_REF.into()))?;

        // Build first, swap second: a ref the builder rejects leaves the old
        // client running and nothing half-switched.
        let next = (self.switch.build_client)(model_ref)
            .await
            .map_err(|e| HandlerError::InvalidParams(format!("model_ref {model_ref:?}: {e:#}")))?;
        if let Some(sid) = session {
            self.sessions
                .set_model(sid, Some((model_ref.to_string(), next)));
            tracing::info!(
                model_ref,
                session = sid,
                "model/set: session client switched"
            );
            return Ok(json!({
                "model_ref": model_ref,
                "effective": "next-turn",
                SCOPE_KEY: SCOPE_SESSION,
                "persisted": false,
            }));
        }
        self.switch.switchable.swap(next);
        tracing::info!(model_ref, "model/set: live client switched");
        Ok(json!({
            "model_ref": model_ref,
            "effective": "next-turn",
            SCOPE_KEY: SCOPE_AGENT,
            "persisted": false,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::switchable::SwitchableLlmClient;
    use crate::llm::{LlmClient, LlmError, LlmRequest, LlmResponse, RequestIntent, StopReason};

    struct FixedClient {
        name: &'static str,
    }

    #[async_trait]
    impl LlmClient for FixedClient {
        async fn generate(&self, _req: LlmRequest) -> Result<LlmResponse, LlmError> {
            Ok(LlmResponse {
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                text: self.name.to_string(),
                input_tokens: 0,
                output_tokens: 0,
                model: self.name.to_string(),
                tool_calls: vec![],
                stop_reason: StopReason::EndTurn,
                registry_key: None,
            })
        }

        fn model_name(&self) -> &str {
            self.name
        }
    }

    fn handle_with(
        factory: crate::llm::fallback::ClientFactory,
    ) -> (ModelSetHandler, Arc<ModelSwitchHandle>) {
        let handle = Arc::new(ModelSwitchHandle {
            switchable: SwitchableLlmClient::new(Arc::new(FixedClient { name: "boot" })),
            build_client: factory,
        });
        (
            ModelSetHandler::new(handle.clone(), SessionOverrides::new()),
            handle,
        )
    }

    /// A factory that builds a client named `name` for any ref.
    fn builds(name: &'static str) -> crate::llm::fallback::ClientFactory {
        Box::new(move |_ref| {
            Box::pin(async move { Ok(Arc::new(FixedClient { name }) as Arc<dyn LlmClient>) })
        })
    }

    fn req() -> LlmRequest {
        LlmRequest {
            messages: vec![],
            temperature: None,
            max_tokens: None,
            tools: vec![],
            intent: RequestIntent::Interactive,
            pin_model_ref: None,
            task_id: None,
            effort: None,
            retrievable: None,
            conversation_id: None,
        }
    }

    async fn answers(handle: &ModelSwitchHandle) -> String {
        handle.switchable.generate(req()).await.unwrap().text
    }

    /// The live client switches and the reply says the disk is still the
    /// caller's to write — the runtime cannot reach its own profile.
    #[tokio::test]
    async fn switches_the_live_client_and_says_it_did_not_persist() {
        let (h, handle) = handle_with(builds("switched"));
        assert_eq!(answers(&handle).await, "boot");

        let out = h
            .handle(
                Some(json!({"model_ref": "new_ref"})),
                &RequestContext::none(),
            )
            .await
            .unwrap();
        assert_eq!(out["model_ref"], "new_ref");
        assert_eq!(out["effective"], "next-turn");
        assert_eq!(out["persisted"], false);
        assert_eq!(answers(&handle).await, "switched");
    }

    #[tokio::test]
    async fn builder_failure_aborts_without_swapping() {
        let (h, handle) = handle_with(Box::new(|r| {
            let err = anyhow::anyhow!("model_ref {r:?} not in registry");
            Box::pin(async move { Err(err) })
        }));

        let err = h
            .handle(Some(json!({"model_ref": "ghost"})), &RequestContext::none())
            .await
            .unwrap_err();
        assert!(matches!(err, HandlerError::InvalidParams(_)));
        assert_eq!(
            answers(&handle).await,
            "boot",
            "old client must keep running"
        );
    }

    /// The bug: `/model` in one murmur window switched every window. A
    /// session-scoped switch must leave the agent's client alone.
    #[tokio::test]
    async fn a_session_switch_leaves_the_agent_client_alone() {
        let (h, handle) = handle_with(builds("switched"));
        let out = h
            .handle(
                Some(json!({"model_ref": "new_ref", "session_id": "win-a"})),
                &RequestContext::none(),
            )
            .await
            .unwrap();
        assert_eq!(out["scope"], "session");
        assert_eq!(answers(&handle).await, "boot", "other windows unchanged");
        let ov = h.sessions.for_turn("win-a").expect("session override");
        assert_eq!(ov.client.unwrap().model_name(), "switched");
        assert_eq!(h.sessions.model_ref("win-a").as_deref(), Some("new_ref"));
        assert!(h.sessions.for_turn("win-b").is_none());

        h.handle(
            Some(json!({"model_ref": null, "session_id": "win-a"})),
            &RequestContext::none(),
        )
        .await
        .unwrap();
        assert!(h.sessions.for_turn("win-a").is_none(), "null clears");
    }

    #[tokio::test]
    async fn missing_model_ref_param_is_invalid() {
        let (h, _) = handle_with(builds("x"));
        let err = h
            .handle(Some(json!({})), &RequestContext::none())
            .await
            .unwrap_err();
        assert!(matches!(err, HandlerError::InvalidParams(_)));
    }

    /// Murmur tells a runtime without sessions from a real failure by this
    /// text (see `MISSING_MODEL_REF`). Pin that a null `model_ref` with no
    /// session — what such a runtime reads a clear as — still produces it.
    #[tokio::test]
    async fn a_null_model_ref_without_a_session_is_the_missing_field_error() {
        let (h, _) = handle_with(builds("x"));
        let err = h
            .handle(Some(json!({"model_ref": null})), &RequestContext::none())
            .await
            .unwrap_err();
        let HandlerError::InvalidParams(msg) = err else {
            panic!("expected InvalidParams");
        };
        assert!(msg.contains(MISSING_MODEL_REF), "{msg}");
    }
}
