//! Newline-delimited JSON-RPC 2.0 over stdio.

use crate::protocol::a2a_server::{Dispatcher, RequestContext};
use futures::StreamExt;
use mur_common::JsonRpcRequest;
use serde_json::Value;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_util::codec::{FramedRead, LinesCodec};

/// Maximum bytes accepted for a single JSON-RPC line. Aligned with
/// `transport::noise::MAX_FRAME_BYTES` (16 MiB). `LinesCodec` enforces this
/// at read time — the buffer never grows beyond this limit before a line is
/// returned or the codec errors out, giving true allocation-bounded reads.
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Capacity of the request-scoped frame queue (deltas, approval prompts, v1
/// stream events, responses). Same bound as the unix socket's per-connection
/// queue.
const REQUEST_FRAME_CAP: usize = 256;

/// How long the last frames get to reach stdout after stdin closes. A turn
/// moved to the background may still hold a sender, so the wait is bounded.
const RESPONSE_DRAIN: std::time::Duration = std::time::Duration::from_secs(2);

/// Write one JSON value as a line. `false` once the writer is gone.
async fn write_line<W: AsyncWrite + Unpin>(w: &tokio::sync::Mutex<W>, v: &Value) -> bool {
    let line = format!("{v}\n");
    let mut w = w.lock().await;
    if w.write_all(line.as_bytes()).await.is_err() {
        return false;
    }
    w.flush().await.is_ok()
}

pub async fn serve_stdio<R, W>(
    dispatcher: Arc<Dispatcher>,
    reader: R,
    writer: W,
    mut notifications: mpsc::Receiver<Value>,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let writer = Arc::new(tokio::sync::Mutex::new(writer));
    let w_notif = writer.clone();
    tokio::spawn(async move {
        while let Some(notif) = notifications.recv().await {
            let _ = write_line(&w_notif, &notif).await;
        }
    });

    // Request-scoped frames (token deltas, approval prompts, v1 stream
    // events) go to this peer's own sink, exactly as on the unix socket. The
    // baked notifier is not used for them: with the socket enabled it fans
    // out to every socket client, which must never see this peer's turn.
    let (frame_tx, mut frame_rx) = mpsc::channel::<Value>(REQUEST_FRAME_CAP);
    let w_req = writer.clone();
    let mut frame_task = tokio::spawn(async move {
        while let Some(v) = frame_rx.recv().await {
            if !write_line(&w_req, &v).await {
                break;
            }
        }
    });
    // Responses share that queue, so a response is never written ahead of a
    // frame its handler sent first (A2A v1 stream order, 3.5.2).
    let responses = frame_tx.clone();
    // stdio is a single peer: whoever launched the runtime, so the owner.
    let ctx = RequestContext {
        notifier: Some(frame_tx),
        ..RequestContext::owner()
    };

    let codec = LinesCodec::new_with_max_length(MAX_LINE_BYTES);
    let mut framed = FramedRead::new(reader, codec);

    while let Some(result) = framed.next().await {
        let line = match result {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(error = %e, "stdio: codec error — discarding frame");
                continue;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: JsonRpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(_) => continue, // silently drop malformed; dispatcher also guards
        };
        let resp = match dispatcher.dispatch(req, &ctx).await {
            Ok(r) => r,
            Err(_) => continue,
        };
        let out = match serde_json::to_value(&resp) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if responses.send(out).await.is_err() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "stdio: stdout closed",
            ));
        }
    }
    drop(ctx);
    drop(responses);
    if tokio::time::timeout(RESPONSE_DRAIN, &mut frame_task)
        .await
        .is_err()
    {
        frame_task.abort();
    }
    Ok(())
}
