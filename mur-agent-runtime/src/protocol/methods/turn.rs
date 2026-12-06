//! turn/* handlers.

use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};
use crate::task_runner::TaskRunner;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;

pub struct TurnSteerHandler {
    pub runner: Arc<TaskRunner>,
}

#[async_trait]
impl MethodHandler for TurnSteerHandler {
    async fn handle(
        &self,
        params: Option<Value>,
        _ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        let p = params.ok_or_else(|| HandlerError::InvalidParams("missing params".into()))?;
        let task_id = p
            .get("task_id")
            .and_then(Value::as_str)
            .ok_or_else(|| HandlerError::InvalidParams("missing task_id".into()))?
            .to_string();
        let message = p
            .get("message")
            .and_then(Value::as_str)
            .ok_or_else(|| HandlerError::InvalidParams("missing message".into()))?;
        if message.trim().is_empty() {
            return Err(HandlerError::InvalidParams("empty steering message".into()));
        }
        self.runner
            .inject_steering(&task_id, message.to_string())
            .await?;
        Ok(json!({"task_id": task_id, "steered": true}))
    }
}

/// `turn/background` (#2712): `{task_id, background?: bool}`, `background`
/// defaulting to `true`. While a turn is in the background an undecided
/// approval parks for a human instead of timing out.
pub struct TurnBackgroundHandler {
    pub runner: Arc<TaskRunner>,
}

#[async_trait]
impl MethodHandler for TurnBackgroundHandler {
    async fn handle(
        &self,
        params: Option<Value>,
        _ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        let p = params.ok_or_else(|| HandlerError::InvalidParams("missing params".into()))?;
        let task_id = p
            .get("task_id")
            .and_then(Value::as_str)
            .ok_or_else(|| HandlerError::InvalidParams("missing task_id".into()))?;
        let background = match p.get("background") {
            None => true,
            Some(v) => v
                .as_bool()
                .ok_or_else(|| HandlerError::InvalidParams("background must be a bool".into()))?,
        };
        self.runner.set_turn_background(task_id, background).await?;
        Ok(json!({
            "task_id": task_id,
            "background": background,
            (mur_common::channel::TURN_BACKGROUND_WRITES_REPLY_KEY):
                background && self.runner.writes_background_replies(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::a2a_server::RequestContext;
    use crate::task_runner::TaskRunner;
    use serde_json::json;
    use std::sync::Arc;

    fn make_handler() -> TurnSteerHandler {
        TurnSteerHandler {
            runner: Arc::new(TaskRunner::new_stub_echo()),
        }
    }

    #[tokio::test]
    async fn turn_steer_missing_params() {
        let h = make_handler();
        let err = h.handle(None, &RequestContext::none()).await.unwrap_err();
        assert!(
            matches!(err, HandlerError::InvalidParams(_)),
            "expected InvalidParams, got {err:?}"
        );
    }

    #[tokio::test]
    async fn turn_steer_missing_task_id() {
        let h = make_handler();
        let err = h
            .handle(
                Some(json!({"message": "use ripgrep"})),
                &RequestContext::none(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, HandlerError::InvalidParams(_)));
    }

    #[tokio::test]
    async fn turn_steer_missing_message() {
        let h = make_handler();
        let err = h
            .handle(Some(json!({"task_id": "t1"})), &RequestContext::none())
            .await
            .unwrap_err();
        assert!(matches!(err, HandlerError::InvalidParams(_)));
    }

    #[tokio::test]
    async fn turn_steer_empty_message() {
        let h = make_handler();
        let err = h
            .handle(
                Some(json!({"task_id": "t1", "message": "   "})),
                &RequestContext::none(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, HandlerError::InvalidParams(_)));
    }

    #[tokio::test]
    async fn turn_steer_task_not_found() {
        let h = make_handler();
        let err = h
            .handle(
                Some(json!({"task_id": "no-such-task", "message": "pivot"})),
                &RequestContext::none(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, HandlerError::TaskNotFound(_)));
    }

    #[tokio::test]
    async fn turn_background_rejects_bad_params() {
        let h = TurnBackgroundHandler {
            runner: Arc::new(TaskRunner::new_stub_echo()),
        };
        let none = h.handle(None, &RequestContext::none()).await.unwrap_err();
        assert!(matches!(none, HandlerError::InvalidParams(_)));
        let no_id = h
            .handle(Some(json!({})), &RequestContext::none())
            .await
            .unwrap_err();
        assert!(matches!(no_id, HandlerError::InvalidParams(_)));
        let bad = h
            .handle(
                Some(json!({"task_id": "t", "background": "yes"})),
                &RequestContext::none(),
            )
            .await
            .unwrap_err();
        assert!(matches!(bad, HandlerError::InvalidParams(_)));
    }

    #[tokio::test]
    async fn turn_background_unknown_turn_is_not_found() {
        let h = TurnBackgroundHandler {
            runner: Arc::new(TaskRunner::new_stub_echo()),
        };
        let err = h
            .handle(Some(json!({"task_id": "ghost"})), &RequestContext::none())
            .await
            .unwrap_err();
        assert!(matches!(err, HandlerError::TaskNotFound(_)), "{err:?}");
    }

    #[tokio::test]
    async fn turn_background_says_whether_the_runtime_writes_the_reply() {
        let runner = Arc::new(TaskRunner::new_stub_echo());
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        runner.register_client_notifier("t", tx, true).await;
        let h = TurnBackgroundHandler { runner };
        let v = h
            .handle(Some(json!({"task_id": "t"})), &RequestContext::none())
            .await
            .unwrap();
        // No channel signer: the client keeps the write.
        assert_eq!(
            v[mur_common::channel::TURN_BACKGROUND_WRITES_REPLY_KEY],
            false
        );
    }
}
