use super::*;
use crate::llm::{LlmClient, LlmError, LlmRequest, LlmResponse, StopReason, StreamDelta};
use crate::protocol::methods::message_send::MessageSendHandler;
use crate::protocol::methods::stream_v1::SendStreamingMessageHandler;
use serde_json::json;
use tokio::sync::{Notify, mpsc};

/// Streams "before ", stops until the test opens the gate, then "after".
struct Gated {
    reached: Arc<Notify>,
    open: Arc<Notify>,
}

#[async_trait]
impl LlmClient for Gated {
    async fn generate(&self, _req: LlmRequest) -> Result<LlmResponse, LlmError> {
        Ok(LlmResponse {
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            text: "before after".into(),
            input_tokens: 3,
            output_tokens: 2,
            model: "gated".into(),
            tool_calls: vec![],
            stop_reason: StopReason::EndTurn,
            registry_key: None,
        })
    }

    async fn generate_stream(
        &self,
        req: LlmRequest,
        sink: mpsc::Sender<StreamDelta>,
    ) -> Result<LlmResponse, LlmError> {
        let say = |t: &str| StreamDelta {
            text: t.into(),
            thinking: false,
        };
        let _ = sink.send(say("before ")).await;
        self.reached.notify_one();
        self.open.notified().await;
        let _ = sink.send(say("after")).await;
        self.generate(req).await
    }

    fn model_name(&self) -> &str {
        "gated"
    }
}

fn v1_ctx(tx: Option<mpsc::Sender<Value>>, id: i64) -> RequestContext {
    RequestContext {
        notifier: tx,
        wire: WireVersion::V1,
        request_id: Some(json!(id)),
        ..RequestContext::owner()
    }
}

fn send_params(id: &str) -> Value {
    json!({
        "task_id": id,
        "message": { "role": "ROLE_USER", "messageId": "m-1", "parts": [{ "text": "hi" }] },
    })
}

fn is_beat(f: &Value) -> bool {
    f.get("method").and_then(Value::as_str) == Some("turn/heartbeat")
}

fn chunk_text(f: &Value) -> Option<&str> {
    f["result"]["artifactUpdate"]["artifact"]["parts"][0]["text"].as_str()
}

fn runner_with(llm: impl LlmClient + 'static) -> Arc<TaskRunner> {
    Arc::new(TaskRunner::with_llm(Arc::new(llm)))
}

#[tokio::test]
async fn a_subscriber_gets_the_task_then_live_events_and_the_end() {
    let reached = Arc::new(Notify::new());
    let open = Arc::new(Notify::new());
    let runner = runner_with(Gated {
        reached: reached.clone(),
        open: open.clone(),
    });

    let (tx, mut rx) = mpsc::channel(64);
    let sender = SendStreamingMessageHandler::new(MessageSendHandler::new(runner.clone()));
    let turn = tokio::spawn(async move {
        sender
            .handle(Some(send_params("t-sub")), &v1_ctx(Some(tx), 1))
            .await
    });
    // Wait until the first chunk is on the sender's wire: the forwarder
    // published it before writing it, so it is behind the subscription.
    reached.notified().await;
    loop {
        let f = rx.recv().await.expect("sender stream open");
        if chunk_text(&f) == Some("before ") {
            break;
        }
    }

    let (stx, mut srx) = mpsc::channel(64);
    let sub = SubscribeToTaskHandler::new(runner.clone());
    let follow = tokio::spawn(async move {
        sub.handle(Some(json!({ "id": "t-sub" })), &v1_ctx(Some(stx), 2))
            .await
    });
    // The opening task frame proves the subscription is in place.
    let first = srx.recv().await.expect("opening frame");
    assert_eq!(first["id"], json!(2));
    assert_eq!(first["result"]["task"]["id"], "t-sub");
    assert_eq!(
        first["result"]["task"]["status"]["state"],
        "TASK_STATE_WORKING"
    );
    open.notify_one();

    let last = follow.await.unwrap().expect("subscription ends cleanly");
    turn.await.unwrap().expect("turn runs");
    let mut frames = vec![];
    while let Ok(f) = srx.try_recv() {
        if !is_beat(&f) {
            frames.push(f);
        }
    }
    for f in &frames {
        assert_eq!(f["id"], json!(2), "subscriber frames carry its own id: {f}");
    }
    let text: String = frames.iter().filter_map(chunk_text).collect();
    assert_eq!(text, "after", "no replay of what came before: {frames:?}");
    let reply: Vec<&Value> = frames
        .iter()
        .map(|f| &f["result"]["artifactUpdate"])
        .filter(|u| u["artifact"]["artifactId"] == "t-sub-reply")
        .collect();
    assert_eq!(reply[0]["append"], false, "this stream starts the artifact");
    assert_eq!(reply.last().unwrap()["lastChunk"], true);
    assert_eq!(last["statusUpdate"]["taskId"], "t-sub");
    assert_eq!(
        last["statusUpdate"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
}

/// A subscriber that reads slowly can still be writing when the turn's id is
/// released and reused. The end it reports is its own turn's.
#[tokio::test]
async fn a_slow_subscriber_reports_its_turns_spend_once_the_id_is_reused() {
    const ID: &str = "t-reused";
    let reached = Arc::new(Notify::new());
    let open = Arc::new(Notify::new());
    let runner = runner_with(Gated {
        reached: reached.clone(),
        open: open.clone(),
    });
    let start = || {
        let (tx, rx) = mpsc::channel(64);
        let h = SendStreamingMessageHandler::new(MessageSendHandler::new(runner.clone()));
        let turn =
            tokio::spawn(
                async move { h.handle(Some(send_params(ID)), &v1_ctx(Some(tx), 1)).await },
            );
        (turn, rx)
    };

    let (first, _first_rx) = start();
    reached.notified().await;
    // Room for one frame: unread, it stops the subscriber before its last.
    let (stx, mut srx) = mpsc::channel(1);
    let sub = SubscribeToTaskHandler::new(runner.clone());
    let follow = tokio::spawn(async move {
        sub.handle(Some(json!({ "id": ID })), &v1_ctx(Some(stx), 2))
            .await
    });
    srx.recv().await.expect("opening frame");
    open.notify_one();
    first.await.unwrap().expect("the first turn ends");

    let (second, _second_rx) = start();
    reached.notified().await;
    assert_eq!(runner.get_usage(ID), None, "the second turn took the id");
    assert!(
        !follow.is_finished(),
        "still writing the first turn's frames"
    );

    while srx.recv().await.is_some() {}
    let last = follow.await.unwrap().expect("subscription ends cleanly");
    let update = &last["statusUpdate"];
    assert_eq!(update["status"]["state"], "TASK_STATE_COMPLETED");
    assert_eq!(update["metadata"]["usage"]["input_tokens"], 3, "{last}");
    assert_eq!(update["metadata"]["usage"]["output_tokens"], 2, "{last}");

    open.notify_one();
    second.await.unwrap().expect("the second turn ends");
}

/// Ends the turn at once, so the task is over before anyone subscribes.
struct Quick;

#[async_trait]
impl LlmClient for Quick {
    async fn generate(&self, _req: LlmRequest) -> Result<LlmResponse, LlmError> {
        Ok(LlmResponse {
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            text: "done".into(),
            input_tokens: 1,
            output_tokens: 1,
            model: "quick".into(),
            tool_calls: vec![],
            stop_reason: StopReason::EndTurn,
            registry_key: None,
        })
    }

    fn model_name(&self) -> &str {
        "quick"
    }
}

#[tokio::test]
async fn an_ended_task_is_an_unsupported_operation_not_an_empty_stream() {
    let runner = runner_with(Quick);
    let (tx, _rx) = mpsc::channel(64);
    SendStreamingMessageHandler::new(MessageSendHandler::new(runner.clone()))
        .handle(Some(send_params("t-done")), &v1_ctx(Some(tx), 1))
        .await
        .expect("turn runs");
    let (stx, mut srx) = mpsc::channel(8);
    let err = SubscribeToTaskHandler::new(runner)
        .handle(Some(json!({ "id": "t-done" })), &v1_ctx(Some(stx), 2))
        .await
        .expect_err("ended");
    assert!(
        matches!(err, HandlerError::UnsupportedOperation(_)),
        "{err:?}"
    );
    assert_eq!(err.code(WireVersion::V1), -32004);
    assert!(
        srx.try_recv().is_err(),
        "no frame for a refused subscription"
    );
}

#[tokio::test]
async fn an_unknown_task_is_task_not_found() {
    let (stx, _srx) = mpsc::channel(8);
    let err = SubscribeToTaskHandler::new(runner_with(Quick))
        .handle(Some(json!({ "id": "nope" })), &v1_ctx(Some(stx), 2))
        .await
        .expect_err("unknown");
    assert!(matches!(err, HandlerError::TaskNotFound(_)), "{err:?}");
}

#[tokio::test]
async fn legacy_callers_and_frameless_transports_are_refused() {
    let h = SubscribeToTaskHandler::new(runner_with(Quick));
    let (stx, _srx) = mpsc::channel(8);
    let legacy = RequestContext {
        notifier: Some(stx),
        ..RequestContext::owner()
    };
    let err = h
        .handle(Some(json!({ "id": "x" })), &legacy)
        .await
        .expect_err("legacy");
    assert!(matches!(err, HandlerError::InvalidRequest(_)), "{err:?}");
    let err = h
        .handle(Some(json!({ "id": "x" })), &v1_ctx(None, 2))
        .await
        .expect_err("no sink");
    assert!(
        matches!(err, HandlerError::UnsupportedCapability(_)),
        "{err:?}"
    );
    let (stx, _srx) = mpsc::channel(8);
    let err = h
        .handle(Some(json!({})), &v1_ctx(Some(stx), 2))
        .await
        .expect_err("no id");
    assert!(matches!(err, HandlerError::InvalidParams(_)), "{err:?}");
}
