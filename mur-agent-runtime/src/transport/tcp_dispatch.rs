//! JSON-RPC dispatch over one authenticated Noise TCP session.
//!
//! The connection gets its own frame sink, exactly as on the unix socket and
//! stdio: token deltas, approval prompts and v1 stream events for a turn this
//! peer started reach this peer only. Without one, `message/send` fell back to
//! the baked notifier, which fans out to every local socket client.
//!
//! Only a `1.0` caller gets the frames. A legacy caller keeps the one
//! request, one reply shape Noise has always had: its frames are dropped.
//! A remote peer cannot hold this machine's approval token, so the turns it
//! starts run with `can_approve: false` and the owner decides instead.

use crate::protocol::a2a_server::{Dispatcher, RequestContext};
use crate::protocol::methods::stream_v1::SEND_STREAMING_MESSAGE;
use crate::transport::tcp::TcpConn;
use mur_common::{JsonRpcError, JsonRpcRequest, JsonRpcResponse, WireVersion};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Capacity of the connection's JSON frame queue (deltas, approval prompts,
/// v1 stream events, responses). Same bound as the other transports.
const FRAME_CAP: usize = 256;

/// The prefix a Noise peer's name carries as a task submitter, so a remote
/// peer that shares a name with a local agent cannot claim that agent's tasks.
pub const NOISE_PEER_PREFIX: &str = "noise:";

/// Trusted peers by the X25519 static key the handshake authenticates.
pub type PeerNames = HashMap<[u8; 32], String>;

/// Methods that start a turn; a remote peer's turn never waits on it for an
/// approval it cannot give.
const TURN_METHODS: &[&str] = &["message/send", SEND_STREAMING_MESSAGE];

/// Serve one connection until the peer hangs up. Requests are answered in
/// order, one at a time, like the unix socket.
pub async fn serve_tcp_conn(dispatcher: Arc<Dispatcher>, peers: Arc<PeerNames>, mut conn: TcpConn) {
    let out = conn.sender();
    let (frame_tx, mut frame_rx) = mpsc::channel::<Value>(FRAME_CAP);
    let pump = tokio::spawn(async move {
        while let Some(v) = frame_rx.recv().await {
            let Ok(bytes) = serde_json::to_vec(&v) else {
                continue;
            };
            if out.send(bytes).await.is_err() {
                break;
            }
        }
    });
    // Responses share the frame queue, so a response is never written ahead
    // of a frame its handler sent first (A2A v1 stream order, 3.5.2).
    let responses = frame_tx.clone();
    let peer_agent = peers
        .get(&conn.peer_static())
        .map(|name| format!("{NOISE_PEER_PREFIX}{name}"));
    let v1_ctx = RequestContext::with_notifier(frame_tx).with_peer_agent(peer_agent.clone());
    let legacy_ctx = RequestContext::with_notifier(discard_sink()).with_peer_agent(peer_agent);

    while let Some(payload) = conn.recv().await {
        let resp = answer(&dispatcher, &payload, &v1_ctx, &legacy_ctx).await;
        let Ok(v) = serde_json::to_value(&resp) else {
            continue;
        };
        if responses.send(v).await.is_err() {
            break;
        }
    }
    drop(v1_ctx);
    drop(legacy_ctx);
    drop(responses);
    // Ends once every frame sender is gone; the transport bounds the drain.
    let _ = pump.await;
}

/// One request in, one well-formed JSON-RPC response out, whatever happens.
async fn answer(
    d: &Dispatcher,
    payload: &[u8],
    v1_ctx: &RequestContext,
    legacy_ctx: &RequestContext,
) -> JsonRpcResponse {
    let mut req: JsonRpcRequest = match serde_json::from_slice(payload) {
        Ok(r) => r,
        Err(e) => return error_response(Value::Null, -32700, format!("parse error: {e}"), None),
    };
    mark_unattended(&mut req);
    let wire = WireVersion::parse(req.a2a_version.as_deref()).unwrap_or_default();
    let ctx = if wire == WireVersion::V1 {
        v1_ctx
    } else {
        legacy_ctx
    };
    match d.dispatch(req, ctx).await {
        Ok(r) => r,
        Err(e) => error_response(Value::Null, e.code(wire), e.to_string(), e.data(wire)),
    }
}

/// Turns a remote peer starts never wait on it for an approval.
fn mark_unattended(req: &mut JsonRpcRequest) {
    if !TURN_METHODS.contains(&req.method.as_str()) {
        return;
    }
    if let Some(p) = req.params.as_mut().and_then(Value::as_object_mut) {
        p.insert("can_approve".into(), json!(false));
    }
}

/// A sink whose frames are read and dropped, so a sender never blocks.
fn discard_sink() -> mpsc::Sender<Value> {
    let (tx, mut rx) = mpsc::channel::<Value>(1);
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    tx
}

fn error_response(id: Value, code: i32, message: String, data: Option<Value>) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0".into(),
        id,
        result: None,
        error: Some(JsonRpcError {
            code,
            message,
            data,
        }),
    }
}

#[cfg(test)]
#[path = "tcp_dispatch_tests.rs"]
mod tests;
