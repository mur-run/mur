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

/// Every frame the handler sent before returning. Nothing is filtered: a
/// v1 stream carries no notification, heartbeats included.
fn drain(rx: &mut mpsc::Receiver<Value>) -> Vec<Value> {
    let mut out = vec![];
    while let Ok(f) = rx.try_recv() {
        out.push(f);
    }
    out
}

/// Answers after a pause long enough for several heartbeats.
struct Slow;

#[async_trait]
impl LlmClient for Slow {
    async fn generate(&self, req: LlmRequest) -> Result<LlmResponse, LlmError> {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        Chunky.generate(req).await
    }

    fn model_name(&self) -> &str {
        "slow"
    }
}

/// An official v1 client fails the whole stream on a JSON-RPC notification
/// (a2a-sdk 1.4.1), so a turn that beats on a legacy connection must not
/// beat on a v1 stream.
#[tokio::test]
async fn a_v1_stream_carries_no_heartbeat() {
    let h = SendStreamingMessageHandler::new(
        MessageSendHandler::new(Arc::new(TaskRunner::with_llm(Arc::new(Slow))))
            .with_heartbeat_interval(std::time::Duration::from_millis(20)),
    );
    let (tx, mut rx) = mpsc::channel(256);
    h.handle(Some(params()), &v1_ctx(Some(tx)))
        .await
        .expect("turn runs");
    let frames = drain(&mut rx);
    assert!(!frames.is_empty());
    for f in &frames {
        assert_eq!(f["id"], json!(7), "{f}");
        assert!(
            f.get("method").is_none(),
            "notification on a v1 stream: {f}"
        );
    }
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
async fn a_preflight_failure_still_opens_the_stream_with_the_task() {
    let (tx, mut rx) = mpsc::channel(64);
    let mut p = params();
    p["needs"] = json!(["write_file"]);
    p["context"] = json!({ "task_id": "ctx-thread" });
    let last = handler()
        .handle(Some(p), &v1_ctx(Some(tx)))
        .await
        .expect("a terminal event, not an RPC error");
    let frames = drain(&mut rx);

    assert_eq!(frames.len(), 1, "only the opening task: {frames:?}");
    assert_eq!(frames[0]["id"], json!(7), "{frames:?}");
    let task = &frames[0]["result"]["task"];
    assert_eq!(task["id"], "t-stream");
    assert_eq!(task["status"]["state"], "TASK_STATE_FAILED");
    assert_eq!(task["contextId"], "ctx-thread", "{task}");
    assert_eq!(last["statusUpdate"]["taskId"], "t-stream", "{last}");
    assert_eq!(
        last["statusUpdate"]["contextId"], task["contextId"],
        "first and last frame must name one context: {last}"
    );
    assert_eq!(
        last["statusUpdate"]["status"]["state"], "TASK_STATE_FAILED",
        "{last}"
    );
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

/// Streams a chunk, parks the task on an approval mid-turn (as the guarded
/// tool path does), resumes it, then streams another chunk.
struct Parker(std::sync::OnceLock<std::sync::Weak<TaskRunner>>);

#[async_trait]
impl LlmClient for Parker {
    async fn generate(&self, req: LlmRequest) -> Result<LlmResponse, LlmError> {
        Chunky.generate(req).await
    }

    async fn generate_stream(
        &self,
        req: LlmRequest,
        sink: mpsc::Sender<StreamDelta>,
    ) -> Result<LlmResponse, LlmError> {
        let chunk = |text: &str| StreamDelta {
            text: text.into(),
            thinking: false,
        };
        let _ = sink.send(chunk("before ")).await;
        let runner = self.0.get().and_then(std::sync::Weak::upgrade).unwrap();
        let reg = runner.registry_for_tests();
        // The parker waits for the stream to carry each change, exactly as
        // `ask_parked` does before the approval prompt goes out.
        reg.park("t-stream")
            .expect("a v1 stream watches")
            .await
            .unwrap();
        // What the approval gate and the beat send while parked: the prompt
        // is folded into the stream, the beat never reaches it.
        let frames = runner.client_notifier_for_tests("t-stream").await.unwrap();
        for method in ["tool/approval_needed", "turn/heartbeat"] {
            let params = json!({ "task_id": "t-stream", "hitl_id": "h1" });
            let frame = json!({ "jsonrpc": "2.0", "method": method, "params": params });
            frames.send(frame).await.unwrap();
        }
        reg.resume("t-stream")
            .expect("still watched")
            .await
            .unwrap();
        let _ = sink.send(chunk("after")).await;
        self.generate(req).await
    }

    fn model_name(&self) -> &str {
        "parker"
    }
}

#[tokio::test]
async fn an_approval_wait_streams_input_required_then_working_in_order() {
    let llm = Arc::new(Parker(std::sync::OnceLock::new()));
    let runner = Arc::new(TaskRunner::with_llm(llm.clone()));
    llm.0.set(Arc::downgrade(&runner)).unwrap();
    let h = SendStreamingMessageHandler::new(MessageSendHandler::new(runner.clone()));
    let (tx, mut rx) = mpsc::channel(64);
    let last = h
        .handle(Some(params()), &v1_ctx(Some(tx)))
        .await
        .expect("turn runs");

    // Reduce the stream to its event kinds, in wire order.
    let seq: Vec<String> = drain(&mut rx)
        .iter()
        .map(|f| {
            let r = &f["result"];
            let prompt = &r["statusUpdate"]["metadata"]["mur.notification"];
            if let Some(m) = prompt["method"].as_str() {
                assert_eq!(prompt["params"]["hitl_id"], "h1");
                format!("prompt:{m}")
            } else if let Some(s) = r["statusUpdate"]["status"]["state"].as_str() {
                s.to_string()
            } else if let Some(t) = r["artifactUpdate"]["artifact"]["parts"][0]["text"].as_str() {
                format!("text:{t}")
            } else if r["artifactUpdate"]["lastChunk"] == true {
                "last".into()
            } else {
                "task".into()
            }
        })
        .collect();
    assert_eq!(
        seq,
        [
            "task",
            "text:before ",
            "TASK_STATE_INPUT_REQUIRED",
            "prompt:tool/approval_needed",
            "TASK_STATE_WORKING",
            "text:after",
            "last",
        ],
    );
    assert_eq!(
        last["statusUpdate"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    // The watcher is gone once the turn ends: a later park tells no one.
    let reg = runner.registry_for_tests();
    reg.transition("t-stream", mur_common::a2a::TaskState::Working);
    assert!(reg.park("t-stream").is_none(), "unwatched after the turn");
}

#[tokio::test]
async fn a_message_send_preflight_failure_sends_no_frame() {
    let (tx, mut rx) = mpsc::channel(64);
    let mut p = params();
    p["needs"] = json!(["write_file"]);
    normalize_message(&mut p);
    let ctx = RequestContext {
        notifier: Some(tx),
        ..RequestContext::owner()
    };
    let task = MessageSendHandler::new(Arc::new(TaskRunner::with_llm(Arc::new(Chunky))))
        .handle(Some(p), &ctx)
        .await
        .expect("a failed task, not an RPC error");
    assert_eq!(task["state"], json!("failed"), "{task}");
    let frames = drain(&mut rx);
    assert!(
        frames.iter().all(|f| f.get("result").is_none()),
        "message/send must not emit a v1 stream frame: {frames:?}"
    );
}

/// The context, state and usage a refused stream ends with are its own, not
/// those of an earlier turn that ran under the same task id.
#[tokio::test]
async fn a_refused_request_reusing_a_held_task_id_ends_in_its_own_context_and_state() {
    let h = handler();
    let mut earlier = params();
    earlier["context"] = json!({ "task_id": "ctx-old" });
    let (tx, _rx) = mpsc::channel(64);
    h.handle(Some(earlier), &v1_ctx(Some(tx)))
        .await
        .expect("the earlier turn runs");
    let runner = h.inner.runner();
    assert!(runner.get_usage("t-stream").is_some(), "earlier spend held");
    assert_eq!(
        runner
            .get_record("t-stream")
            .map(|r| r.context_id)
            .as_deref(),
        Some("ctx-old")
    );

    let (tx, mut rx) = mpsc::channel(64);
    let mut p = params();
    p["needs"] = json!(["write_file"]);
    p["context"] = json!({ "task_id": "ctx-new" });
    let last = h
        .handle(Some(p), &v1_ctx(Some(tx)))
        .await
        .expect("a terminal event, not an RPC error");
    let first = &drain(&mut rx)[0]["result"]["task"];
    let status = &last["statusUpdate"];
    assert_eq!(first["contextId"], "ctx-new");
    assert_eq!(status["contextId"], "ctx-new", "{last}");
    assert_eq!(status["status"]["state"], "TASK_STATE_FAILED", "{last}");
    assert!(
        status.get("metadata").is_none(),
        "no spend from the earlier turn: {last}"
    );
}

/// A runner that finished one turn as `t-stream`, then began to drain: the
/// next request under that id is refused before it is registered.
async fn drained_after_a_turn() -> Arc<TaskRunner> {
    let runner = Arc::new(TaskRunner::with_llm(Arc::new(Chunky)));
    let (tx, _rx) = mpsc::channel(64);
    SendStreamingMessageHandler::new(MessageSendHandler::new(runner.clone()))
        .handle(Some(params()), &v1_ctx(Some(tx)))
        .await
        .expect("the earlier turn runs");
    assert!(runner.get_usage("t-stream").is_some(), "earlier spend held");
    runner.begin_drain();
    runner
}

#[tokio::test]
async fn a_drained_stream_reusing_a_held_task_id_ends_in_its_own_state() {
    let runner = drained_after_a_turn().await;
    let (tx, _rx) = mpsc::channel(64);
    let last = SendStreamingMessageHandler::new(MessageSendHandler::new(runner))
        .handle(Some(params()), &v1_ctx(Some(tx)))
        .await
        .expect("a terminal event, not an RPC error");
    let status = &last["statusUpdate"];
    assert_eq!(status["status"]["state"], "TASK_STATE_FAILED", "{last}");
    assert!(
        status.get("metadata").is_none(),
        "no spend from the earlier turn: {last}"
    );
}

#[tokio::test]
async fn a_drained_send_reusing_a_held_task_id_returns_its_own_state() {
    let runner = drained_after_a_turn().await;
    let mut p = params();
    p["context"] = json!({ "task_id": "ctx-new" });
    let out = MessageSendHandler::new(runner)
        .handle(Some(p), &v1_ctx(None))
        .await
        .expect("a failed task, not an RPC error");
    let task = &out["task"];
    assert_eq!(task["status"]["state"], "TASK_STATE_FAILED", "{out}");
    assert_eq!(task["contextId"], "ctx-new", "{out}");
    assert!(
        task["metadata"].get("usage").is_none(),
        "no spend from the earlier turn: {out}"
    );
}

/// The refused request never became the task, so `GetTask` must keep
/// answering with what the earlier turn said.
#[tokio::test]
async fn a_drained_request_leaves_the_held_tasks_contents_alone() {
    let runner = drained_after_a_turn().await;
    let before = runner.get_contents("t-stream").expect("earlier contents");
    MessageSendHandler::new(runner.clone())
        .handle(Some(params()), &v1_ctx(None))
        .await
        .expect("a failed task, not an RPC error");
    let after = runner.get_contents("t-stream").expect("still held");
    assert_eq!(
        serde_json::to_value(&after).unwrap(),
        serde_json::to_value(&before).unwrap()
    );
}

/// Parks inside the model call until released, so a test can act mid-turn.
struct Gated {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl LlmClient for Gated {
    async fn generate(&self, req: LlmRequest) -> Result<LlmResponse, LlmError> {
        self.entered.notify_one();
        self.release.notified().await;
        Chunky.generate(req).await
    }

    async fn generate_stream(
        &self,
        req: LlmRequest,
        _sink: mpsc::Sender<StreamDelta>,
    ) -> Result<LlmResponse, LlmError> {
        self.generate(req).await
    }

    fn model_name(&self) -> &str {
        "gated"
    }
}

/// Upper bound on each wait in the eviction test, so a regression fails
/// instead of hanging.
const WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// More fillers than any registry cap this test should meet.
const MAX_FILLERS: usize = 100_000;

/// A long turn whose record is evicted and recreated under its own id still
/// ends in the context it opened with.
#[tokio::test]
async fn a_turn_whose_record_is_evicted_mid_turn_ends_in_its_opening_context() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let runner = Arc::new(TaskRunner::with_llm(Arc::new(Gated {
        entered: entered.clone(),
        release: release.clone(),
    })));
    let h = SendStreamingMessageHandler::new(MessageSendHandler::new(runner.clone()));
    let (tx, mut rx) = mpsc::channel(64);
    let mut p = params();
    p["context"] = json!({ "task_id": "ctx-thread" });
    let turn = tokio::spawn(async move { h.handle(Some(p), &v1_ctx(Some(tx))).await });

    tokio::time::timeout(WAIT, entered.notified())
        .await
        .expect("the turn reaches the model");
    assert_eq!(
        runner
            .get_record("t-stream")
            .map(|r| r.context_id)
            .as_deref(),
        Some("ctx-thread")
    );
    let registry = runner.registry_for_tests();
    let mut n = 0;
    while runner.get_record("t-stream").is_some() {
        assert!(n < MAX_FILLERS, "the record was never evicted");
        registry.begin(
            &format!("filler-{n}"),
            None,
            mur_common::a2a::TaskState::Completed,
        );
        n += 1;
    }
    release.notify_one();

    let last = tokio::time::timeout(WAIT, turn)
        .await
        .expect("the turn ends")
        .unwrap()
        .expect("turn runs");
    let first = &drain(&mut rx)[0]["result"]["task"];
    let status = &last["statusUpdate"];
    assert_eq!(first["contextId"], "ctx-thread");
    assert_eq!(status["contextId"], "ctx-thread", "{last}");
    assert_eq!(status["status"]["state"], "TASK_STATE_COMPLETED", "{last}");
}

/// The same stream over stdio: every event is a line on stdout carrying the
/// request id, opening with the task and ending with the terminal status.
#[tokio::test]
async fn a_v1_stream_runs_over_stdio() {
    use crate::protocol::a2a_server::Dispatcher;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex};

    let mut d = Dispatcher::new();
    d.register(SEND_STREAMING_MESSAGE, Box::new(handler()));
    let (client, server) = duplex(1 << 16);
    let (server_read, server_write) = tokio::io::split(server);
    let (_notif_tx, notif_rx) = mpsc::channel(4);
    tokio::spawn(crate::transport::stdio::serve_stdio(
        Arc::new(d),
        server_read,
        server_write,
        notif_rx,
    ));
    let (client_read, mut client_write) = tokio::io::split(client);
    let req = json!({
        "jsonrpc": "2.0", "id": 7, "a2a_version": "1.0",
        "method": SEND_STREAMING_MESSAGE, "params": params(),
    });
    client_write
        .write_all(format!("{req}\n").as_bytes())
        .await
        .unwrap();

    let mut lines = BufReader::new(client_read).lines();
    let mut frames = vec![];
    while let Some(line) = lines.next_line().await.unwrap() {
        let f: Value = serde_json::from_str(&line).unwrap();
        assert!(
            f.get("method").is_none(),
            "notification on a v1 stream: {f}"
        );
        let done = f["result"]["statusUpdate"]["status"]["state"] == "TASK_STATE_COMPLETED";
        frames.push(f);
        if done {
            break;
        }
    }
    assert!(frames.iter().all(|f| f["id"] == json!(7)), "{frames:?}");
    assert_eq!(frames[0]["result"]["task"]["id"], "t-stream");
    let text: String = frames
        .iter()
        .map(|f| &f["result"]["artifactUpdate"])
        .filter(|u| u["artifact"]["artifactId"] == "t-stream-reply")
        .filter_map(|u| u["artifact"]["parts"][0]["text"].as_str())
        .collect();
    assert_eq!(text, "hello world");
}

/// Fills a legacy caller's queue it never reads, then parks the task the way
/// `ask_parked` does and reports whether the park handed back an ack to wait
/// on. Waiting there would hold the approval prompt behind the stuck frames.
struct StuckParker {
    runner: std::sync::OnceLock<std::sync::Weak<TaskRunner>>,
    ack: std::sync::Mutex<Option<bool>>,
}

#[async_trait]
impl LlmClient for StuckParker {
    async fn generate(&self, req: LlmRequest) -> Result<LlmResponse, LlmError> {
        Chunky.generate(req).await
    }

    async fn generate_stream(
        &self,
        req: LlmRequest,
        sink: mpsc::Sender<StreamDelta>,
    ) -> Result<LlmResponse, LlmError> {
        for _ in 0..8 {
            let _ = sink
                .send(StreamDelta {
                    text: "x".into(),
                    thinking: false,
                })
                .await;
        }
        // Let the forwarder block on the full client queue.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let runner = self
            .runner
            .get()
            .and_then(std::sync::Weak::upgrade)
            .unwrap();
        let ack = runner.registry_for_tests().park("t-stream");
        *self.ack.lock().unwrap() = Some(ack.is_some());
        runner.registry_for_tests().resume("t-stream");
        self.generate(req).await
    }

    fn model_name(&self) -> &str {
        "stuck-parker"
    }
}

#[tokio::test]
async fn a_legacy_caller_that_stops_reading_never_holds_the_approval() {
    let llm = Arc::new(StuckParker {
        runner: std::sync::OnceLock::new(),
        ack: std::sync::Mutex::new(None),
    });
    let runner = Arc::new(TaskRunner::with_llm(llm.clone()));
    llm.runner.set(Arc::downgrade(&runner)).unwrap();
    let h = MessageSendHandler::new(runner.clone());
    // Room for one frame, and nobody reads it.
    let (tx, mut rx) = mpsc::channel(1);
    let mut p = params();
    normalize_message(&mut p);
    let ctx = RequestContext {
        wire: WireVersion::Legacy,
        ..v1_ctx(Some(tx))
    };
    let turn = tokio::spawn(async move { h.handle(Some(p), &ctx).await });
    let parked = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(acked) = *llm.ack.lock().unwrap() {
                return acked;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the park returned while the client was not reading");
    assert!(!parked, "a legacy stream must not hand the parker an ack");
    // Now read, so the turn can finish.
    while !turn.is_finished() {
        let _ = tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv()).await;
    }
    turn.await.unwrap().expect("turn");
}

#[tokio::test]
async fn v1_send_message_wraps_the_full_task_and_legacy_stays_bare() {
    let h = MessageSendHandler::new(Arc::new(TaskRunner::with_llm(Arc::new(Chunky))));
    let (tx, _rx) = mpsc::channel(64);
    let v1 = h
        .handle(Some(params()), &v1_ctx(Some(tx)))
        .await
        .expect("turn");
    let task = &v1["task"];
    assert_eq!(task["id"], "t-stream", "{v1}");
    assert_eq!(task["status"]["state"], "TASK_STATE_COMPLETED");
    assert_eq!(task["history"][0]["role"], "ROLE_USER");
    assert_eq!(task["artifacts"][0]["parts"][0]["text"], "hello world");
    assert!(task["metadata"]["usage"].is_object(), "{task}");

    let (tx, _rx) = mpsc::channel(64);
    let mut p = params();
    normalize_message(&mut p);
    let ctx = RequestContext {
        wire: WireVersion::Legacy,
        ..v1_ctx(Some(tx))
    };
    let legacy = h.handle(Some(p), &ctx).await.expect("turn");
    assert!(legacy.get("task").is_none(), "{legacy}");
    assert_eq!(legacy["state"], "completed");
}

#[tokio::test]
async fn a_v1_stream_reads_every_part_kind() {
    let mut p = params();
    p["message"]["parts"] = json!([
        { "text": "look" },
        { "raw": "aGk=", "mediaType": "image/png" },
        { "url": "https://example.com/a.pdf", "mediaType": "application/pdf" },
        { "data": { "k": 1 } },
    ]);
    let (tx, _rx) = mpsc::channel(64);
    let last = handler()
        .handle(Some(p), &v1_ctx(Some(tx)))
        .await
        .expect("every v1 part kind is read");
    assert_eq!(
        last["statusUpdate"]["status"]["state"], "TASK_STATE_COMPLETED",
        "{last}"
    );
}
