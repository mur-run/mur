use super::*;
use crate::llm::{LlmClient, LlmError, LlmRequest, LlmResponse, StopReason};
use crate::task_runner::TaskRunner;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Streams one reasoning chunk and two reply chunks, then ends the turn.
struct Chunky;

#[async_trait]
impl LlmClient for Chunky {
    async fn generate(&self, _req: LlmRequest) -> Result<LlmResponse, LlmError> {
        Ok(LlmResponse {
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            text: "hello world".into(),
            input_tokens: 3,
            output_tokens: 2,
            model: "chunky".into(),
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
        for (text, thinking) in [("hmm", true), ("hello ", false), ("world", false)] {
            let _ = sink
                .send(StreamDelta {
                    text: text.into(),
                    thinking,
                })
                .await;
        }
        self.generate(req).await
    }

    fn model_name(&self) -> &str {
        "chunky"
    }
}

fn handler() -> SendStreamingMessageHandler {
    SendStreamingMessageHandler::new(MessageSendHandler::new(Arc::new(TaskRunner::with_llm(
        Arc::new(Chunky),
    ))))
}

fn v1_ctx(tx: Option<mpsc::Sender<Value>>) -> RequestContext {
    RequestContext {
        notifier: tx,
        wire: WireVersion::V1,
        request_id: Some(json!(7)),
        ..RequestContext::owner()
    }
}

fn params() -> Value {
    json!({
        "task_id": "t-stream",
        "message": { "role": "ROLE_USER", "messageId": "m-1", "parts": [{ "text": "hi" }] },
    })
}

/// Every frame the handler sent before returning, heartbeats dropped.
fn drain(rx: &mut mpsc::Receiver<Value>) -> Vec<Value> {
    let mut out = vec![];
    while let Ok(f) = rx.try_recv() {
        if f.get("method").and_then(Value::as_str) != Some("turn/heartbeat") {
            out.push(f);
        }
    }
    out
}

#[tokio::test]
async fn a_v1_stream_opens_with_the_task_appends_artifacts_and_ends_with_status() {
    let (tx, mut rx) = mpsc::channel(64);
    let last = handler()
        .handle(Some(params()), &v1_ctx(Some(tx)))
        .await
        .expect("turn runs");
    let frames = drain(&mut rx);

    // Every event is a JSON-RPC response carrying the request id; none is
    // the legacy `message/delta`.
    for f in &frames {
        assert_eq!(f["id"], json!(7), "{f}");
        assert!(f.get("method").is_none(), "notification leaked: {f}");
    }
    let first = &frames[0]["result"]["task"];
    assert_eq!(first["id"], "t-stream");
    assert_eq!(first["contextId"], "t-stream");
    assert_eq!(first["status"]["state"], "TASK_STATE_WORKING");

    let updates: Vec<&Value> = frames[1..]
        .iter()
        .map(|f| &f["result"]["artifactUpdate"])
        .collect();
    assert!(updates.iter().all(|u| u.is_object()), "{frames:?}");
    let reply: Vec<&&Value> = updates
        .iter()
        .filter(|u| u["artifact"]["artifactId"] == "t-stream-reply")
        .collect();
    let text: String = reply
        .iter()
        .filter_map(|u| u["artifact"]["parts"][0]["text"].as_str())
        .collect();
    assert_eq!(text, "hello world");
    assert_eq!(reply[0]["append"], false, "first chunk starts the artifact");
    assert_eq!(reply[1]["append"], true);
    assert_eq!(reply.last().unwrap()["lastChunk"], true);
    let thinking: Vec<&&Value> = updates
        .iter()
        .filter(|u| u["artifact"]["artifactId"] == "t-stream-thinking")
        .collect();
    assert_eq!(thinking[0]["artifact"]["metadata"][THINKING_KEY], true);
    assert_eq!(thinking.last().unwrap()["lastChunk"], true);

    let status = &last["statusUpdate"];
    assert_eq!(status["taskId"], "t-stream");
    assert_eq!(status["status"]["state"], "TASK_STATE_COMPLETED");
    assert!(status["metadata"]["usage"].is_object(), "{last}");
}

#[tokio::test]
async fn a_legacy_caller_is_refused_and_no_turn_runs() {
    let (tx, mut rx) = mpsc::channel(8);
    let ctx = RequestContext {
        wire: WireVersion::Legacy,
        ..v1_ctx(Some(tx))
    };
    let err = handler()
        .handle(Some(params()), &ctx)
        .await
        .expect_err("legacy refused");
    assert!(matches!(err, HandlerError::InvalidRequest(_)), "{err}");
    assert!(rx.try_recv().is_err(), "nothing was streamed");
}

#[tokio::test]
async fn a_transport_without_a_per_connection_sink_is_refused() {
    let err = handler()
        .handle(Some(params()), &v1_ctx(None))
        .await
        .expect_err("no sink");
    assert!(
        matches!(err, HandlerError::UnsupportedCapability(_)),
        "{err}"
    );
}

#[tokio::test]
async fn message_send_still_streams_message_delta() {
    let (tx, mut rx) = mpsc::channel(64);
    let h = MessageSendHandler::new(Arc::new(TaskRunner::with_llm(Arc::new(Chunky))));
    let mut p = params();
    p["message"] = json!({ "role": "user", "parts": [{ "kind": "text", "text": "hi" }] });
    h.handle(Some(p), &v1_ctx(Some(tx))).await.expect("turn");
    let frames = drain(&mut rx);
    assert!(!frames.is_empty());
    assert!(
        frames
            .iter()
            .all(|f| f["method"] == "message/delta" && f.get("id").is_none()),
        "{frames:?}"
    );
}

#[test]
fn a_v1_message_is_rewritten_to_the_legacy_shape_and_legacy_passes_through() {
    let mut p = params();
    normalize_message(&mut p);
    let m: mur_common::a2a::Message = serde_json::from_value(p["message"].clone()).unwrap();
    assert_eq!(m.role, "user");
    assert!(matches!(&m.parts[0], mur_common::a2a::MessagePart::Text { text } if text == "hi"));

    let legacy =
        json!({ "message": { "role": "agent", "parts": [{ "kind": "text", "text": "x" }] } });
    let mut same = legacy.clone();
    normalize_message(&mut same);
    assert_eq!(same, legacy);
}

#[test]
fn closing_marks_only_the_artifacts_that_were_opened() {
    let mut s = V1Stream::new(json!(1), "t", Some("c"));
    assert!(s.closing().is_empty());
    s.delta(&StreamDelta {
        text: "a".into(),
        thinking: false,
    });
    let close = s.closing();
    assert_eq!(close.len(), 1);
    let u = &close[0]["result"]["artifactUpdate"];
    assert_eq!(u["contextId"], "c");
    assert_eq!(u["artifact"]["artifactId"], "t-reply");
    assert_eq!(u["lastChunk"], true);
}
