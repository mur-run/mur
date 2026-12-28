//! The MCP shim: stdio to a spawned CLI, unix socket to the agent.
//!
//! `--mcp-config` hands the CLI a command to spawn, so this runs as a child
//! of the CLI, which is a child of MUR. It therefore cannot reach
//! `GuardedToolCall` — a different process holds it — and it does not try.
//! The shim owns no tools, no policy and no vault. Every obligation stays on
//! the agent's side of the socket, which is what keeps the
//! one-execution-path test meaningful across the process split.
//!
//! See `docs/superpowers/specs/2026-09-16-mur-tool-mcp-server-design.md`.

use mur_mcp_proto::{Incoming, Request, read_incoming};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, oneshot};

/// Answers still owed to us by the agent, by request id. `None` once the agent
/// closed the connection: nothing more will be answered.
type Pending = Arc<Mutex<Option<HashMap<String, oneshot::Sender<Value>>>>>;

const AGENT_GONE: &str = "agent closed the connection";

pub async fn run(socket: std::path::PathBuf, task_id: String) -> anyhow::Result<()> {
    let stream = tokio::net::UnixStream::connect(&socket)
        .await
        .map_err(|e| anyhow::anyhow!("connect {}: {e}", socket.display()))?;
    let (sock_read, sock_write) = stream.into_split();
    let sock_write = Arc::new(Mutex::new(sock_write));

    let pending_calls: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
    let agent_gone = tokio_util::sync::CancellationToken::new();

    // ── socket reader: method results ──
    {
        let pending_calls = pending_calls.clone();
        let agent_gone = agent_gone.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(sock_read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                // Approval prompts are not ours to show (#2747): the spawning
                // turn's client keeps them, and with none our `tools/call`
                // takes the headless path, which prompts nobody. Should one
                // arrive anyway, it is dropped and the gate fails closed.
                if v.get("method").and_then(|m| m.as_str()) == Some("tool/approval_needed") {
                    tracing::warn!("approval prompt routed to the MCP shim; ignored (#2747)");
                    continue;
                }
                if let Some(id) = v.get("id").and_then(id_key)
                    && let Some(tx) = pending_calls
                        .lock()
                        .await
                        .as_mut()
                        .and_then(|p| p.remove(&id))
                {
                    let _ = tx.send(v);
                }
            }
            // Dropping the senders fails the call in flight. Without this the
            // CLI waits forever on an agent that died without stopping it.
            pending_calls.lock().await.take();
            agent_gone.cancel();
        });
    }

    // Redeem the ticket before serving anything: every tool this turn runs
    // comes through us, so no tool of this turn can race us to it. Without a
    // ticket we still serve — denials need no proof — but allows then fail
    // closed at the agent.
    let mut next_id: u64 = 0;
    hello(&sock_write, &pending_calls, &mut next_id, &task_id).await;

    // ── stdin reader: the CLI's requests ──
    let (req_tx, mut req_rx) = tokio::sync::mpsc::channel::<Request>(16);
    {
        // Blocking: stdin has no async form here, and this thread does
        // nothing but read, so it may block freely.
        std::thread::spawn(move || {
            let stdin = std::io::stdin();
            let mut lock = stdin.lock();
            while let Some(inc) = read_incoming(&mut lock) {
                match inc {
                    Incoming::Request(r) => {
                        if req_tx.blocking_send(r).is_err() {
                            break;
                        }
                    }
                    // We send the CLI no requests, so no answer is owed.
                    Incoming::Response(resp) => {
                        tracing::debug!(resp = %resp, "unsolicited response from the CLI");
                    }
                    Incoming::Unparseable(raw) => {
                        tracing::warn!(raw = %raw, "unparseable frame from the CLI");
                    }
                }
            }
        });
    }

    loop {
        tokio::select! {
            Some(req) = req_rx.recv() => {
                let resp = serve(&req, &task_id, &sock_write, &pending_calls, &mut next_id).await;
                write_stdout(&resp).await;
            }
            // Checked between calls, so one in flight is still answered.
            _ = agent_gone.cancelled() => break,
            else => break,
        }
    }
    Ok(())
}

/// How often and how long `shim/hello` retries a `not ready` answer — the
/// narrow window between the CLI spawning and the runtime recording its pid.
const HELLO_ATTEMPTS: u32 = 5;
const HELLO_RETRY: std::time::Duration = std::time::Duration::from_millis(100);

async fn hello(
    sock: &Arc<Mutex<tokio::net::unix::OwnedWriteHalf>>,
    pending: &Pending,
    next_id: &mut u64,
    task_id: &str,
) {
    // Left in the env: it is single-use, so once redeemed it is worth nothing.
    let Ok(ticket) = std::env::var(crate::hitl::shim_ticket::SHIM_TICKET_ENV) else {
        tracing::warn!("no shim ticket in env; approvals from this CLI will be refused");
        return;
    };
    let params = json!({ "task_id": task_id, "ticket": ticket });
    for attempt in 1..=HELLO_ATTEMPTS {
        match call_agent(sock, pending, next_id, "shim/hello", params.clone()).await {
            Ok(_) => return,
            Err(e)
                if e.ends_with(crate::hitl::shim_ticket::NOT_READY) && attempt < HELLO_ATTEMPTS =>
            {
                tokio::time::sleep(HELLO_RETRY).await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "shim hello refused; approvals from this CLI will be refused");
                return;
            }
        }
    }
}

/// JSON-RPC ids are numbers or strings; both key the same map.
fn id_key(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

async fn write_stdout(v: &Value) {
    let mut out = tokio::io::stdout();
    let mut bytes = serde_json::to_vec(v).unwrap_or_default();
    bytes.push(b'\n');
    let _ = out.write_all(&bytes).await;
    let _ = out.flush().await;
}

async fn serve(
    req: &Request,
    task_id: &str,
    sock: &Arc<Mutex<tokio::net::unix::OwnedWriteHalf>>,
    pending: &Pending,
    next_id: &mut u64,
) -> Value {
    let id = req.id.clone().unwrap_or(Value::Null);
    match req.method.as_str() {
        "initialize" => json!({
            "jsonrpc": "2.0", "id": id,
            "result": {
                // The closure needs its type: `params` is `Option<Value>`
                // and inference has nothing else to go on here.
                "protocolVersion": req.params.as_ref()
                    .and_then(|p: &Value| p.get("protocolVersion").cloned())
                    .unwrap_or_else(|| json!("2025-11-25")),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "mur", "version": env!("CARGO_PKG_VERSION") },
            }
        }),
        "tools/list" => match call_agent(sock, pending, next_id, "tools/list", json!({})).await {
            Ok(v) => json!({"jsonrpc": "2.0", "id": id, "result": {"tools": v["tools"]}}),
            Err(e) => rpc_error(id, &e),
        },
        "tools/call" => {
            let p = req.params.clone().unwrap_or(Value::Null);
            let args = p.get("arguments").cloned().unwrap_or(json!({}));
            let params = json!({
                "task_id": task_id,
                "name": p.get("name").cloned().unwrap_or(Value::Null),
                "arguments": args,
                // We cannot approve: an elicitation answer may come from a
                // headless or auto-accepting client, never seen by a person
                // (#2747). The spawning turn's own client keeps its prompts;
                // with none, the call takes the headless path (remembered
                // decision, parking window, refusal) like `mur agent send`.
                "can_approve": false,
            });
            match call_agent(sock, pending, next_id, "tools/call", params).await {
                Ok(v) => json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {
                        "content": [{"type": "text", "text": v["content"].as_str().unwrap_or("")}],
                        "isError": v["is_error"].as_bool().unwrap_or(false),
                    }
                }),
                // Fail closed and visibly: the model is told the call failed
                // rather than handed a fabricated empty success.
                Err(e) => json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {
                        "content": [{"type": "text", "text": format!("MUR agent unreachable: {e}")}],
                        "isError": true,
                    }
                }),
            }
        }
        _ => rpc_error(id, &format!("method not found: {}", req.method)),
    }
}

fn rpc_error(id: Value, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": message}})
}

async fn call_agent(
    sock: &Arc<Mutex<tokio::net::unix::OwnedWriteHalf>>,
    pending: &Pending,
    next_id: &mut u64,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    *next_id += 1;
    let id = format!("shim-{next_id}");
    let (tx, rx) = oneshot::channel();
    pending
        .lock()
        .await
        .as_mut()
        .ok_or(AGENT_GONE)?
        .insert(id.clone(), tx);
    let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    let mut bytes = serde_json::to_vec(&frame).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    sock.lock()
        .await
        .write_all(&bytes)
        .await
        .map_err(|e| e.to_string())?;
    let v = rx.await.map_err(|_| AGENT_GONE)?;
    if let Some(err) = v.get("error") {
        return Err(err["message"].as_str().unwrap_or("agent error").to_string());
    }
    Ok(v.get("result").cloned().unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_numeric_and_a_string_id_key_the_same_map() {
        // JSON-RPC allows both, and the peer picks. Keying on only one shape
        // would strand every answer the other kind of peer sends.
        assert_eq!(id_key(&json!("e-1")).as_deref(), Some("e-1"));
        assert_eq!(id_key(&json!(7)).as_deref(), Some("7"));
        assert!(id_key(&Value::Null).is_none());
    }
}
