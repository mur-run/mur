#![cfg(unix)]
//! A v1 `SendStreamingMessage` that the dispatch preflight refuses, end to
//! end over the unix socket: exactly two frames — the failed task, then the
//! failed `statusUpdate` — and both name one request, one task, one context.

use async_trait::async_trait;
use mur_agent_runtime::llm::{LlmClient, LlmError, LlmRequest, LlmResponse};
use mur_agent_runtime::protocol::a2a_server::Dispatcher;
use mur_agent_runtime::protocol::methods::message_send::MessageSendHandler;
use mur_agent_runtime::protocol::methods::stream_v1::{
    SEND_STREAMING_MESSAGE, SendStreamingMessageHandler,
};
use mur_agent_runtime::task_runner::TaskRunner;
use mur_agent_runtime::transport::unix_socket::serve_unix;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

/// The preflight refuses before any model call; reaching this is a failure.
struct NeverCalled;

#[async_trait]
impl LlmClient for NeverCalled {
    async fn generate(&self, _req: LlmRequest) -> Result<LlmResponse, LlmError> {
        panic!("a preflight-refused task must not reach the model");
    }
    fn model_name(&self) -> &str {
        "never-called"
    }
}

const REQUEST_ID: i64 = 42;
const TASK_ID: &str = "t-refused";
const CONTEXT_ID: &str = "ctx-not-the-task-id";
/// How long to listen past the terminal frame for one that should not come.
const AFTER_TERMINAL: Duration = Duration::from_millis(300);

#[tokio::test]
async fn a_refused_stream_sends_task_then_status_with_one_context() {
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("s.sock");
    let (_notif_tx, notif_rx) = mpsc::channel(16);
    let runner = Arc::new(TaskRunner::with_llm(Arc::new(NeverCalled)));
    let mut d = Dispatcher::new();
    d.register(
        SEND_STREAMING_MESSAGE,
        Box::new(SendStreamingMessageHandler::new(MessageSendHandler::new(
            runner,
        ))),
    );
    let (d, path) = (Arc::new(d), sock.clone());
    tokio::spawn(async move {
        let _ = serve_unix(d, path, notif_rx).await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let (read, mut write) = UnixStream::connect(&sock).await.unwrap().into_split();
    let req = json!({
        "jsonrpc": "2.0",
        "id": REQUEST_ID,
        "method": SEND_STREAMING_MESSAGE,
        "a2a_version": "1.0",
        "params": {
            "task_id": TASK_ID,
            "context": { "task_id": CONTEXT_ID },
            "needs": ["write_file"],
            "message": {
                "role": "ROLE_USER", "messageId": "m-1", "parts": [{ "text": "hi" }]
            },
        },
    });
    write
        .write_all((req.to_string() + "\n").as_bytes())
        .await
        .unwrap();

    let mut reader = BufReader::new(read);
    let mut frames: Vec<Value> = vec![];
    loop {
        let mut line = String::new();
        match tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await {
            Ok(Ok(n)) if n > 0 => {
                let v: Value = serde_json::from_str(line.trim()).unwrap();
                if v.get("method").and_then(Value::as_str) == Some("turn/heartbeat") {
                    continue;
                }
                let done = v["result"].get("statusUpdate").is_some() || v.get("error").is_some();
                frames.push(v);
                if done {
                    break;
                }
            }
            _ => break,
        }
    }

    // Nothing follows the terminal frame: the stream is over.
    loop {
        let mut line = String::new();
        match tokio::time::timeout(AFTER_TERMINAL, reader.read_line(&mut line)).await {
            Ok(Ok(n)) if n > 0 => {
                let v: Value = serde_json::from_str(line.trim()).unwrap();
                if v.get("method").and_then(Value::as_str) != Some("turn/heartbeat") {
                    panic!("a frame after the terminal statusUpdate: {v:#}");
                }
            }
            _ => break,
        }
    }

    assert_eq!(frames.len(), 2, "task then statusUpdate: {frames:#?}");
    let task = &frames[0]["result"]["task"];
    let update = &frames[1]["result"]["statusUpdate"];
    assert!(task.is_object(), "first frame is the task: {frames:#?}");
    assert!(
        update.is_object(),
        "last frame is the statusUpdate: {frames:#?}"
    );
    for f in &frames {
        assert_eq!(f["id"], json!(REQUEST_ID), "{f}");
    }
    assert_eq!(task["status"]["state"], "TASK_STATE_FAILED");
    assert_eq!(update["status"]["state"], "TASK_STATE_FAILED");
    assert_eq!(task["id"], TASK_ID);
    assert_eq!(update["taskId"], TASK_ID);
    assert_eq!(task["contextId"], CONTEXT_ID);
    assert_eq!(update["contextId"], CONTEXT_ID);
}
