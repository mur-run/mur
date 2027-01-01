//! Mac-side relay client for the mobile voice endpoint (P4).
//!
//! Connects to `<relay_url>/api/v1/relay/ws` using the configured API key.
//! The relay forwards phone `ClientFrame` bytes wrapped as:
//!
//!   `{ "type": "mobile_frame", "conn": "<id>", "payload": <ClientFrame JSON> }`
//!
//! `conn` names the phone's connection to the relay. This task unwraps the
//! frames, signs the phone in the way the LAN does (`crate::phone`), and sends
//! `ServerFrame` bytes back wrapped the same way, under the same name.
//!
//! Reconnects indefinitely with exponential backoff (1 s → 60 s).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use mur_common::mobile::{ClientFrame, ServerFrame};
use mur_core::a2a_dial::{DialMode, dial_method};
use mur_core::mobile::PhoneRequest;
use serde_json::{Value, json};
use tokio_tungstenite::{
    connect_async_tls_with_config,
    tungstenite::{Message, client::IntoClientRequest},
};

use crate::phone::{Session, is_sign_in, read_call, reject};

/// Announced to the relay when connecting. `mobile_conn` promises that a
/// session ends when the phone connection's name changes; the relay links no
/// phone to a Mac that does not promise it.
const CAPABILITIES: [&str; 2] = ["mobile_relay", "mobile_conn"];
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const RELAY_WS_PATH: &str = "/api/v1/relay/ws";

/// Spawn the relay mobile client task; runs forever (reconnects on drop).
pub fn spawn(
    mur_home: PathBuf,
    relay_url: String,
    api_key: String,
    enroll_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
) {
    // One channel watcher for the whole relay task (mirrors the LAN server):
    // filesystem changes under <home>/channels/ fan out via this broadcast so
    // each connection can push `channel.updated` and a relay-only phone gets
    // live updates instead of polling. Forgotten because the relay task lives
    // for the process lifetime — exactly one watcher, no leak per reconnect or
    // per supervised restart.
    let (chan_tx, _chan_rx) = tokio::sync::broadcast::channel::<String>(256);
    {
        let tx = chan_tx.clone();
        let home = mur_home.clone();
        std::thread::spawn(move || {
            match mur_channel::watch::watch_channels(&home, move |channel_id| {
                let _ = tx.send(channel_id);
            }) {
                Ok(w) => std::mem::forget(w),
                Err(e) => tracing::warn!("mobile relay channel watcher failed: {e:#}"),
            }
        });
    }

    mur_daemon::supervise::spawn("mobile-relay", move || {
        run(
            mur_home.clone(),
            relay_url.clone(),
            api_key.clone(),
            chan_tx.clone(),
            enroll_lock.clone(),
        )
    });
}

async fn run(
    mur_home: PathBuf,
    relay_url: String,
    api_key: String,
    chan_tx: tokio::sync::broadcast::Sender<String>,
    enroll_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
) {
    let mut delay = Duration::from_secs(1);
    loop {
        match run_once(&mur_home, &relay_url, &api_key, &chan_tx, &enroll_lock).await {
            Ok(()) => {
                tracing::info!("mobile relay: clean disconnect");
                delay = Duration::from_secs(1);
            }
            Err(e) => {
                tracing::warn!(error = %e, backoff_secs = delay.as_secs(), "mobile relay: disconnected");
            }
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(60));
    }
}

async fn run_once(
    mur_home: &Path,
    relay_url: &str,
    api_key: &str,
    chan_tx: &tokio::sync::broadcast::Sender<String>,
    enroll_lock: &tokio::sync::Mutex<()>,
) -> Result<()> {
    let ws_url = format!("{}{RELAY_WS_PATH}", relay_url.trim_end_matches('/'));

    let mut req = ws_url.into_client_request()?;
    req.headers_mut()
        .insert("Authorization", format!("Bearer {api_key}").try_into()?);

    let (ws, _) = connect_async_tls_with_config(req, None, false, None).await?;
    let (mut write, mut read) = ws.split();

    // Register with the relay hub.
    let heartbeat = serde_json::to_string(&json!({
        "type": "heartbeat",
        "agent_id": "mur-mobile-relay",
        "capabilities": CAPABILITIES,
    }))?;
    write.send(Message::Text(heartbeat.into())).await?;
    tracing::info!("mobile relay: connected to {}", relay_url);

    let mut hb_interval = tokio::time::interval(HEARTBEAT_INTERVAL);
    hb_interval.tick().await; // skip first immediate tick

    let mut line = Line::default();
    // Live channel-update feed for this connection.
    let mut chan_rx = chan_tx.subscribe();

    loop {
        tokio::select! {
            _ = hb_interval.tick() => {
                let hb = serde_json::to_string(&json!({
                    "type": "heartbeat",
                    "agent_id": "mur-mobile-relay",
                }))?;
                write.send(Message::Text(hb.into())).await?;
            }

            Ok(channel_id) = chan_rx.recv() => {
                // Only a signed-in phone hears about channels. A lagged receiver
                // simply drops the missed id (the phone resyncs via ChannelQuery).
                if line.session.phone(mur_home).is_some() {
                    relay_send(
                        &mut write,
                        &line.conn,
                        &ServerFrame::Event {
                            name: "channel.updated".to_string(),
                            payload: json!({ "channel_id": channel_id }),
                        },
                    )
                    .await?;
                }
            }

            msg = read.next() => {
                let msg = match msg {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => return Err(e.into()),
                    None => return Ok(()),
                };

                let txt = match msg {
                    Message::Text(t) => t.to_string(),
                    Message::Close(_) => return Ok(()),
                    _ => continue,
                };

                let envelope: Value = match serde_json::from_str(&txt) {
                    Ok(v) => v,
                    Err(_) => continue,
                };

                match envelope.get("type").and_then(|t| t.as_str()) {
                    Some("heartbeat_ack") => {
                        tracing::debug!("mobile relay: heartbeat_ack");
                    }
                    Some("command") => {
                        handle_relay_command(mur_home, &mut write, &envelope).await;
                    }
                    Some("mobile_frame") => {
                        let payload = match envelope.get("payload") {
                            Some(p) => p.to_string(),
                            None => continue,
                        };
                        let conn = envelope.get("conn").and_then(Value::as_str).unwrap_or("");
                        if conn.is_empty() {
                            // This relay does not say when the phone changes, so
                            // no session on it could be trusted.
                            relay_send(&mut write, conn, &reject("this relay is out of date"))
                                .await?;
                            continue;
                        }
                        if line.conn != conn {
                            line = Line {
                                conn: conn.to_string(),
                                ..Line::default()
                            };
                        }
                        let frame: ClientFrame = match serde_json::from_str(&payload) {
                            Ok(f) => f,
                            Err(e) => {
                                tracing::warn!(error = %e, "mobile relay: bad ClientFrame");
                                continue;
                            }
                        };
                        if let Err(e) =
                            handle_frame(mur_home, &mut write, &mut line, enroll_lock, frame).await
                        {
                            tracing::warn!(error = %e, "mobile relay: frame handling error");
                        }
                    }
                    Some(t) => tracing::debug!("mobile relay: ignoring type={t}"),
                    None => {}
                }
            }
        }
    }
}

type WsWrite = futures_util::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    Message,
>;

/// The phone on the line. The relay carries one at a time and names each
/// connection; another name is another phone, which starts from nothing.
#[derive(Default)]
struct Line {
    conn: String,
    session: Session,
    /// Audio of the utterance being spoken.
    audio: Vec<u8>,
}

async fn handle_frame(
    home: &Path,
    write: &mut WsWrite,
    line: &mut Line,
    enroll_lock: &tokio::sync::Mutex<()>,
    frame: ClientFrame,
) -> Result<()> {
    use base64::Engine as _;

    if is_sign_in(&frame) {
        line.audio.clear();
        let reply = line.session.sign_in(home, enroll_lock, frame).await;
        return relay_send(write, &line.conn, &reply).await;
    }
    let Some(phone) = line.session.phone(home).cloned() else {
        return relay_send(write, &line.conn, &reject("not paired")).await;
    };

    match frame {
        ClientFrame::Hello { .. }
        | ClientFrame::HelloInit { .. }
        | ClientFrame::HelloProof { .. }
        | ClientFrame::Resume { .. }
        | ClientFrame::ResumeProof { .. } => {} // the sign-in, above

        ClientFrame::Envelope { envelope } => match read_call(&phone, &envelope) {
            Err(why) => relay_send(write, &line.conn, &reject(why)).await?,
            // v4c: an authoritative HITL approval rides a signed envelope, so the
            // gate-releasing write only fires for a signature-checked frame.
            Ok(PhoneRequest::AnswerHitl(params)) => {
                if let Some((channel_id, hitl_id)) =
                    mur_core::mobile::respond_hitl_from_params(home, &params)
                {
                    let ack = ServerFrame::Event {
                        name: "hitl.ack".to_string(),
                        payload: json!({ "hitl_id": hitl_id, "channel_id": channel_id }),
                    };
                    deliver(home, write, line, &ack).await?;
                }
            }
            Ok(PhoneRequest::Say { text, channel_id }) => {
                agent_turn(home, write, line, &phone.agent, &text, channel_id).await?;
            }
        },

        ClientFrame::AudioStreamStart { .. } => {
            line.audio.clear();
        }

        ClientFrame::AudioChunk { data } => {
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&data) {
                line.audio.extend_from_slice(&bytes);
            }
        }

        ClientFrame::ChannelQuery {
            op,
            channel_id,
            since_seq,
        } => {
            let payload = mur_core::mobile::channel_query(home, &op, channel_id, since_seq)
                .unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "mobile relay: channel_query failed");
                    serde_json::Value::Array(vec![])
                });
            deliver(home, write, line, &ServerFrame::ChannelData { op, payload }).await?;
        }

        ClientFrame::AudioStreamEnd => {
            let pcm = std::mem::take(&mut line.audio);
            let home_c = home.to_path_buf();
            let outcome =
                tokio::task::spawn_blocking(move || crate::stt_sink::transcribe(&home_c, &pcm))
                    .await
                    .unwrap_or(crate::stt_sink::SttOutcome::Empty);

            let text = match outcome {
                crate::stt_sink::SttOutcome::Text(t) => t,
                crate::stt_sink::SttOutcome::Empty => return Ok(()),
                crate::stt_sink::SttOutcome::ModelsMissing => {
                    let agent = &phone.agent;
                    let hint = format!(
                        "語音模型尚未安裝。請在 Mac 上執行 `mur agent voice {agent} download`（約 1.4 GB），完成後重啟 daemon 再用語音對話。"
                    );
                    let reply = ServerFrame::Event {
                        name: "mobile.reply".to_string(),
                        payload: json!({ "text": hint }),
                    };
                    deliver(home, write, line, &reply).await?;
                    return Ok(());
                }
            };

            let transcript = ServerFrame::Transcript {
                text: text.clone(),
                is_final: true,
            };
            if deliver(home, write, line, &transcript).await? {
                agent_turn(home, write, line, &phone.agent, &text, None).await?;
            }
        }
    }
    Ok(())
}

async fn agent_turn(
    home: &Path,
    write: &mut WsWrite,
    line: &mut Line,
    agent: &str,
    user_text: &str,
    channel_id: Option<String>,
) -> Result<()> {
    let home_c = home.to_path_buf();
    let agent_c = agent.to_string();
    let target = channel_id.clone();
    let mut params = mur_core::mobile::message_params(agent, user_text);
    let dialed = tokio::task::spawn_blocking(move || {
        mur_core::mobile::check_turn_channel(&home_c, target.as_deref())?;
        mur_core::mobile::name_conversation(&home_c, &agent_c, target.as_deref(), &mut params);
        dial_method(&home_c, &agent_c, "message/send", params, DialMode::Auto)
    })
    .await;

    let declined = matches!(&dialed, Ok(Ok(task)) if mur_core::mobile::task_declined(task));
    let reply_text = match dialed {
        Ok(Ok(v)) => extract_reply_text(&v),
        Ok(Err(e)) => format!("[error] {e}"),
        Err(e) => format!("[error] dial task: {e}"),
    };

    if !reply_text.starts_with("[error]") {
        mur_core::mobile::persist_mobile_exchange_into(
            home,
            agent,
            channel_id.as_deref(),
            user_text,
            &reply_text,
            declined,
        );
    }
    let reply = ServerFrame::Event {
        name: "mobile.reply".to_string(),
        payload: json!({ "text": reply_text }),
    };
    if !deliver(home, write, line, &reply).await? {
        return Ok(());
    }

    if !reply_text.starts_with("[error]") {
        let home_c = home.to_path_buf();
        let text = reply_text.clone();
        if let Some((b64, sample_rate)) =
            tokio::task::spawn_blocking(move || crate::tts_sink::synthesize(&home_c, &text))
                .await
                .unwrap_or(None)
        {
            let audio = ServerFrame::AudioChunk {
                base64: b64,
                sample_rate,
                done: true,
            };
            deliver(home, write, line, &audio).await?;
        }
    }
    Ok(())
}

/// Send something only a paired phone may see. `false`: the phone has been
/// removed meanwhile, and was told so.
async fn deliver(
    home: &Path,
    write: &mut WsWrite,
    line: &mut Line,
    frame: &ServerFrame,
) -> Result<bool> {
    let paired = line.session.phone(home).is_some();
    let refusal = reject("not paired");
    relay_send(write, &line.conn, if paired { frame } else { &refusal }).await?;
    Ok(paired)
}

async fn relay_send(write: &mut WsWrite, conn: &str, frame: &ServerFrame) -> Result<()> {
    let wrapped = json!({ "type": "mobile_frame", "conn": conn, "payload": frame });
    write
        .send(Message::Text(wrapped.to_string().into()))
        .await?;
    Ok(())
}

/// Handles a `{"type":"command", "id", "action", "params"}` frame from the
/// mur-server relay (`internal/relay/hub.go` `Command`/`sendToAgent`). Only
/// `action == "install_request"` is implemented today (Dashboard "Install to
/// Hub" button). Always acks with a `result` frame carrying the same `id` —
/// `Hub.SendCommand` blocks on that ack to consider the command delivered —
/// so this never lets a bad/unknown payload hang the caller or crash the
/// relay read loop.
async fn handle_relay_command(mur_home: &Path, write: &mut WsWrite, envelope: &Value) {
    let Some(cmd_id) = envelope.get("id").and_then(|v| v.as_str()) else {
        tracing::warn!("mobile relay: command frame missing id, dropping");
        return;
    };
    let action = envelope.get("action").and_then(|v| v.as_str());

    let (success, error) = match action {
        Some("install_request") => {
            match serde_json::from_value::<mur_core::install_request::InstallRequest>(
                envelope
                    .get("params")
                    .cloned()
                    .unwrap_or(Value::Null)
                    .as_object()
                    .map(|obj| {
                        let mut obj = obj.clone();
                        obj.insert("request_id".to_string(), json!(cmd_id));
                        Value::Object(obj)
                    })
                    .unwrap_or(Value::Null),
            ) {
                Ok(req) => {
                    match mur_core::install_request::record_install_request(mur_home, &req) {
                        Ok(_) => (true, None),
                        Err(e) => {
                            tracing::warn!(error = %e, "mobile relay: record_install_request failed");
                            (false, Some(e.to_string()))
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "mobile relay: bad install_request params");
                    (false, Some(format!("bad install_request params: {e}")))
                }
            }
        }
        other => {
            tracing::warn!(action = ?other, "mobile relay: unknown command action");
            (false, Some(format!("unknown action: {other:?}")))
        }
    };

    let result = json!({
        "type": "result",
        "id": cmd_id,
        "success": success,
        "data": Value::Null,
        "error": error,
    });
    if let Ok(text) = serde_json::to_string(&result)
        && let Err(e) = write.send(Message::Text(text.into())).await
    {
        tracing::warn!(error = %e, "mobile relay: failed to send command result");
    }
}

// --- helpers ---

fn extract_reply_text(value: &Value) -> String {
    if let Some(messages) = value.get("messages").and_then(|m| m.as_array()) {
        for message in messages.iter().rev() {
            let role = message.get("role").and_then(|r| r.as_str()).unwrap_or("");
            if (role == "agent" || role == "assistant")
                && let Some(parts) = message.get("parts").and_then(|p| p.as_array())
            {
                let text: String = parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(|t| t.as_str()))
                    .collect::<Vec<_>>()
                    .join("");
                if !text.is_empty() {
                    return text;
                }
            }
        }
    }
    if let Some(text) = value.get("text").and_then(|t| t.as_str()) {
        return text.to_string();
    }
    "[no reply]".to_string()
}

#[cfg(test)]
mod tests;
