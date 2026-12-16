//! The frame sink of one v1 stream: nothing but stream events reach the wire.
//!
//! An official A2A v1 client checks every event on a stream for `result` or
//! `error` and fails the whole stream on anything else (verified against
//! `a2a-sdk` 1.4.1, `JsonRpcTransport.send_message_streaming`): one
//! JSON-RPC notification ends it. So a v1 stream carries none.
//!
//! Everything this turn would send as a notification goes through this sink
//! first, which keeps the stream to responses with the request `id`:
//!
//! - `tool/approval_needed` and `tool/approval_extended` become a
//!   `statusUpdate` with `TASK_STATE_INPUT_REQUIRED` whose `metadata` holds
//!   the notification under [`NOTIFICATION_KEY`] as `{method, params}`, so a
//!   v1 client still gets what it needs to answer the approval.
//! - Every other notification (`turn/heartbeat`, `step/*`, `message/delta`
//!   live warnings, egress notices) is dropped. A newline transport has no
//!   way to send a keepalive a v1 client would skip; an HTTP binding would
//!   send an SSE comment line instead.

use crate::protocol::methods::stream_v1::V1Stream;
use mur_common::a2a::TaskState;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

/// Key under a `statusUpdate`'s `metadata` carrying a folded notification.
pub(crate) const NOTIFICATION_KEY: &str = "mur.notification";

/// Notifications a v1 stream carries, folded into a `statusUpdate`.
const FOLDED_METHODS: [&str; 2] = [
    "tool/approval_needed",
    crate::hitl::batch::APPROVAL_EXTENDED_METHOD,
];

/// Same bound as a connection's frame queue.
const SINK_CAP: usize = 256;

/// Key of the in-band marker [`V1Sink::flush`] sends. It has no `id` and no
/// `method`, so it cannot be a frame anyone else sends.
const FLUSH_KEY: &str = "mur.v1_sink_flush";

pub(crate) struct V1Sink {
    tx: mpsc::Sender<Value>,
    flushed: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

impl V1Sink {
    /// A sink in front of `out` for the stream `v`.
    pub(crate) fn new(out: mpsc::Sender<Value>, v: V1Stream) -> Self {
        let (tx, mut rx) = mpsc::channel::<Value>(SINK_CAP);
        let flushed: Arc<Mutex<Option<oneshot::Sender<()>>>> = Arc::default();
        let on_flush = flushed.clone();
        tokio::spawn(async move {
            while let Some(frame) = rx.recv().await {
                if frame.get(FLUSH_KEY).is_some() {
                    if let Some(done) = on_flush.lock().unwrap_or_else(|e| e.into_inner()).take() {
                        let _ = done.send(());
                    }
                    continue;
                }
                let Some(frame) = v1_frame(&v, frame) else {
                    continue;
                };
                if out.send(frame).await.is_err() {
                    break; // the caller is gone
                }
            }
            // A marker left in the queue is never read: release its waiter.
            on_flush.lock().unwrap_or_else(|e| e.into_inner()).take();
        });
        Self { tx, flushed }
    }

    /// What the turn sends its frames to.
    pub(crate) fn sender(&self) -> mpsc::Sender<Value> {
        self.tx.clone()
    }

    /// Wait until every frame sent before this call has reached the wire, so
    /// the method response the dispatcher writes next comes after them.
    pub(crate) async fn flush(&self) {
        let (done, wait) = oneshot::channel();
        *self.flushed.lock().unwrap_or_else(|e| e.into_inner()) = Some(done);
        if self.tx.send(json!({ FLUSH_KEY: true })).await.is_ok() {
            // A sink whose caller left drops the marker's ack: done either way.
            let _ = wait.await;
        }
    }
}

/// `frame` as the stream carries it, or `None` when it carries nothing.
fn v1_frame(v: &V1Stream, frame: Value) -> Option<Value> {
    if frame.get("id").is_some() {
        return Some(frame); // already a stream event
    }
    let method = frame.get("method").and_then(Value::as_str)?;
    if !FOLDED_METHODS.contains(&method) {
        return None;
    }
    let mut update = v.status(&TaskState::InputRequired);
    update["result"]["statusUpdate"]["metadata"] = json!({
        NOTIFICATION_KEY: { "method": method, "params": frame["params"] },
    });
    Some(update)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream() -> V1Stream {
        V1Stream::new(json!(7), "t", None)
    }

    #[test]
    fn a_stream_event_passes_unchanged() {
        let f = json!({ "jsonrpc": "2.0", "id": 7, "result": { "task": {} } });
        assert_eq!(v1_frame(&stream(), f.clone()), Some(f));
    }

    #[test]
    fn a_heartbeat_and_other_notifications_are_dropped() {
        for m in [
            "turn/heartbeat",
            "step/started",
            "message/delta",
            "egress/denied",
        ] {
            let f = json!({ "jsonrpc": "2.0", "method": m, "params": {} });
            assert_eq!(v1_frame(&stream(), f), None, "{m}");
        }
    }

    #[test]
    fn an_approval_prompt_becomes_an_input_required_status_update() {
        let params = json!({ "task_id": "t", "hitl_id": "h1", "tool_name": "bash" });
        for m in FOLDED_METHODS {
            let f = json!({ "jsonrpc": "2.0", "method": m, "params": params });
            let out = v1_frame(&stream(), f).expect("carried");
            assert_eq!(out["id"], json!(7));
            assert!(out.get("method").is_none(), "{out}");
            let u = &out["result"]["statusUpdate"];
            assert_eq!(u["status"]["state"], "TASK_STATE_INPUT_REQUIRED");
            assert_eq!(u["metadata"][NOTIFICATION_KEY]["method"], m);
            assert_eq!(u["metadata"][NOTIFICATION_KEY]["params"], params);
        }
    }

    #[tokio::test]
    async fn flush_returns_once_earlier_frames_are_out_in_order() {
        let (out, mut rx) = mpsc::channel(16);
        let sink = V1Sink::new(out, stream());
        let tx = sink.sender();
        tx.send(json!({ "id": 7, "result": 1 })).await.unwrap();
        tx.send(json!({ "method": "turn/heartbeat" }))
            .await
            .unwrap();
        tx.send(json!({ "id": 7, "result": 2 })).await.unwrap();
        sink.flush().await;
        assert_eq!(rx.try_recv().unwrap()["result"], 1);
        assert_eq!(rx.try_recv().unwrap()["result"], 2);
        assert!(
            rx.try_recv().is_err(),
            "the heartbeat and marker never reach the wire"
        );
    }
}
