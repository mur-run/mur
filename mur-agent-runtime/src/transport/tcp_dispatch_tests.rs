use super::*;
use crate::llm::{LlmClient, LlmError, LlmRequest, LlmResponse, StopReason, StreamDelta};
use crate::protocol::a2a_server::{HandlerError, MethodHandler};
use crate::protocol::methods::message_send::MessageSendHandler;
use crate::protocol::methods::stream_v1::{SEND_STREAMING_MESSAGE, SendStreamingMessageHandler};
use crate::task_runner::TaskRunner;
use crate::transport::tcp::{TcpConnector, TcpTransportConfig, spawn_tcp_listener};
use async_trait::async_trait;
use mur_common::identity::AgentIdentity;
use serde_json::json;
use std::sync::Mutex;

/// Streams two reply chunks, then ends the turn.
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
        for text in ["hello ", "world"] {
            let _ = sink
                .send(StreamDelta {
                    text: text.into(),
                    thinking: false,
                })
                .await;
        }
        self.generate(req).await
    }

    fn model_name(&self) -> &str {
        "chunky"
    }
}

/// One observed request: did it carry a notifier, and which peer sent it.
type Seen = (bool, Option<String>);

/// Records what each request's context looked like.
#[derive(Default)]
struct Probe(Arc<Mutex<Vec<Seen>>>);

#[async_trait]
impl MethodHandler for Probe {
    async fn handle(
        &self,
        _params: Option<Value>,
        ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        self.0
            .lock()
            .unwrap()
            .push((ctx.notifier.is_some(), ctx.peer_agent.clone()));
        Ok(json!("ok"))
    }
}

/// A listener serving `d` for one trusted client named `peer`.
async fn listen(
    d: Dispatcher,
    peer: &str,
) -> (
    TcpConnector,
    mpsc::Sender<()>,
    crate::transport::tcp::TcpListenerHandle,
) {
    let server_id = Arc::new(AgentIdentity::generate());
    let client_id = Arc::new(AgentIdentity::generate());
    let client_pub =
        *x25519_dalek::PublicKey::from(&client_id.to_x25519_static_secret()).as_bytes();
    let d = Arc::new(d);
    let names = Arc::new(PeerNames::from([(client_pub, peer.to_string())]));
    let (shutdown_tx, shutdown_rx) = mpsc::channel(1);
    let handle = spawn_tcp_listener(
        TcpTransportConfig {
            bind: "127.0.0.1:0".into(),
        },
        server_id.clone(),
        Arc::new(move |conn| serve_tcp_conn(d.clone(), names.clone(), conn)),
        Arc::new(vec![client_pub]),
        shutdown_rx,
    )
    .await
    .unwrap();
    let server_pub = x25519_dalek::PublicKey::from(&server_id.to_x25519_static_secret());
    let conn = TcpConnector::dial(
        &handle.local_addr().to_string(),
        client_id,
        server_pub.as_bytes(),
    )
    .await
    .unwrap();
    (conn, shutdown_tx, handle)
}

async fn recv_json(conn: &mut TcpConnector) -> Value {
    serde_json::from_slice(&conn.recv().await.unwrap()).unwrap()
}

/// A `1.0` caller streams a turn over Noise: every event carries the request
/// id, the task opens it, the reply arrives as artifact chunks and the
/// terminal status closes it.
#[tokio::test]
async fn a_v1_stream_runs_over_noise() {
    let mut d = Dispatcher::new();
    d.register(
        SEND_STREAMING_MESSAGE,
        Box::new(SendStreamingMessageHandler::new(MessageSendHandler::new(
            Arc::new(TaskRunner::with_llm(Arc::new(Chunky))),
        ))),
    );
    let (mut conn, shutdown_tx, handle) = listen(d, "alice").await;
    let req = json!({
        "jsonrpc": "2.0", "id": 7, "a2a_version": "1.0",
        "method": SEND_STREAMING_MESSAGE,
        "params": {
            "task_id": "t-noise",
            "message": { "role": "ROLE_USER", "messageId": "m-1", "parts": [{ "text": "hi" }] },
        },
    });
    conn.send(req.to_string().as_bytes()).await.unwrap();

    let mut frames = vec![];
    loop {
        let f = tokio::time::timeout(std::time::Duration::from_secs(10), recv_json(&mut conn))
            .await
            .expect("the stream ends");
        assert!(
            f.get("method").is_none(),
            "notification on a v1 stream: {f}"
        );
        let state = f["result"]["statusUpdate"]["status"]["state"].clone();
        frames.push(f);
        if state.as_str().is_some_and(|s| s != "TASK_STATE_WORKING") {
            break;
        }
    }
    assert!(frames.iter().all(|f| f["id"] == json!(7)), "{frames:?}");
    assert_eq!(frames[0]["result"]["task"]["id"], "t-noise");
    let last = frames.last().unwrap();
    assert_eq!(
        last["result"]["statusUpdate"]["status"]["state"], "TASK_STATE_COMPLETED",
        "{last}"
    );
    let text: String = frames
        .iter()
        .map(|f| &f["result"]["artifactUpdate"])
        .filter(|u| u["artifact"]["artifactId"] == "t-noise-reply")
        .filter_map(|u| u["artifact"]["parts"][0]["text"].as_str())
        .collect();
    assert_eq!(text, "hello world");

    drop(shutdown_tx);
    handle.await_shutdown().await;
}

/// Every request on a Noise connection carries that connection's frame sink
/// and names the peer with the `noise:` prefix, so it cannot pass for a
/// local agent of the same name.
#[tokio::test]
async fn a_noise_request_gets_its_sink_and_a_prefixed_peer_name() {
    let probe = Probe::default();
    let seen = probe.0.clone();
    let mut d = Dispatcher::new();
    d.register("probe", Box::new(probe));
    let (mut conn, shutdown_tx, handle) = listen(d, "alice").await;
    for id in [1, 2] {
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": "probe" });
        conn.send(req.to_string().as_bytes()).await.unwrap();
        let resp = recv_json(&mut conn).await;
        assert_eq!(resp["id"], json!(id));
        assert_eq!(resp["result"], "ok");
    }
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(true, Some("noise:alice".to_string())); 2]
    );
    drop(shutdown_tx);
    handle.await_shutdown().await;
}

/// A frame that is not JSON-RPC still gets a well-formed error reply.
#[tokio::test]
async fn a_malformed_frame_gets_a_parse_error() {
    let (mut conn, shutdown_tx, handle) = listen(Dispatcher::new(), "alice").await;
    conn.send(b"not json").await.unwrap();
    let resp = recv_json(&mut conn).await;
    assert_eq!(resp["error"]["code"], -32700, "{resp}");
    drop(shutdown_tx);
    handle.await_shutdown().await;
}

/// Records the params each request arrived with, and sends one frame first.
#[derive(Default)]
struct Chatty(Arc<Mutex<Vec<Option<Value>>>>);

#[async_trait]
impl MethodHandler for Chatty {
    async fn handle(
        &self,
        params: Option<Value>,
        ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        self.0.lock().unwrap().push(params);
        if let Some(n) = &ctx.notifier {
            let _ = n.send(json!({ "method": "frame" })).await;
        }
        Ok(json!("ok"))
    }
}

/// A legacy caller keeps one request, one reply: frames its handler sends
/// are dropped, so the next thing on the wire is the response.
#[tokio::test]
async fn a_legacy_noise_caller_gets_only_the_reply() {
    let mut d = Dispatcher::new();
    d.register("chatty", Box::new(Chatty::default()));
    let (mut conn, shutdown_tx, handle) = listen(d, "alice").await;
    let req = json!({ "jsonrpc": "2.0", "id": 7, "method": "chatty" });
    conn.send(req.to_string().as_bytes()).await.unwrap();
    let resp = recv_json(&mut conn).await;
    assert_eq!(resp["id"], 7, "{resp}");
    assert_eq!(resp["result"], "ok");

    let req = json!({ "jsonrpc": "2.0", "id": 8, "method": "chatty", "a2a_version": "1.0" });
    conn.send(req.to_string().as_bytes()).await.unwrap();
    assert_eq!(recv_json(&mut conn).await["method"], "frame");
    assert_eq!(recv_json(&mut conn).await["id"], 8);
    drop(shutdown_tx);
    handle.await_shutdown().await;
}

/// A turn a remote peer starts never waits on it for an approval, even if
/// the peer asks to answer them.
#[tokio::test]
async fn a_noise_turn_cannot_approve() {
    let chatty = Chatty::default();
    let seen = chatty.0.clone();
    let mut d = Dispatcher::new();
    d.register("message/send", Box::new(chatty));
    let (mut conn, shutdown_tx, handle) = listen(d, "alice").await;
    let req = json!({
        "jsonrpc": "2.0", "id": 1, "method": "message/send",
        "params": { "can_approve": true },
    });
    conn.send(req.to_string().as_bytes()).await.unwrap();
    assert_eq!(recv_json(&mut conn).await["id"], 1);
    let params = seen.lock().unwrap()[0].clone().unwrap();
    assert_eq!(params["can_approve"], false, "{params}");
    drop(shutdown_tx);
    handle.await_shutdown().await;
}
