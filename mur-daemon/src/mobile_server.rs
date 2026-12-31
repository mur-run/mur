//! LAN WebSocket endpoint for the MUR mobile app (P1).
//!
//! Binds a LAN-reachable address (default `0.0.0.0:9430`, override with
//! `MUR_MOBILE_PORT` / `MUR_MOBILE_BIND`) and serves
//! [`mur_common::mobile::MOBILE_WS_PATH`]. Flow:
//!
//! 1. The phone signs in (`crate::phone`): a new one proves it holds the
//!    single-use token from the QR, a paired one signs a challenge with its
//!    key. Neither the token nor a public key alone opens a session.
//! 2. It may then read channels, send audio, and send [`ClientFrame::Envelope`]
//!    requests signed by the key that signed in: a message, which is dialed to
//!    the agent via `mur_core::a2a_dial`, or an answer to an approval. The
//!    pairing is checked again for every frame in either direction.
//! 3. Each turn is also mirrored to `~/.mur/agents/<agent>/mobile-events.jsonl`
//!    — the sink the Hub tails to show the same conversation (P1 #3b wires the
//!    Hub renderer).
//!
//! The link itself is plain `ws://`: someone who can read the LAN's traffic can
//! read what is said on it.

use anyhow::{Context, Result};
use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use axum::routing::get;
use base64::Engine as _;
use chrono::Utc;
use mur_common::mobile::{ClientFrame, MOBILE_WS_PATH, ServerFrame};
use mur_core::a2a_dial::{DialMode, dial_method};
use mur_core::mobile::PhoneRequest;
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::phone::{Session, read_call, reject};

// Ports, bind address, token paths, and the default agent live in
// `mur_core::mobile` so the daemon and the `mur agent pair` CLI agree.

#[derive(Clone)]
struct MobileState {
    mur_home: PathBuf,
    /// Cross-transport enrollment lock: held during window-claim + add_paired so
    /// a single-use window can never enroll two devices (LAN + relay race).
    enroll_lock: Arc<tokio::sync::Mutex<()>>,
    /// Broadcast channel used to push `channel.updated` events to all
    /// connected phones while they're online.
    chan_tx: tokio::sync::broadcast::Sender<String>,
}

/// Spawn the mobile WebSocket server as a background tokio task (best-effort).
pub fn spawn(mur_home: PathBuf, enroll_lock: Arc<tokio::sync::Mutex<()>>) {
    // The channel watcher is leaked on purpose, so it is started once here and not by the
    // supervised server, which would leak another one on every restart.
    let (chan_tx, _chan_rx) = tokio::sync::broadcast::channel::<String>(256);
    {
        let tx = chan_tx.clone();
        let home = mur_home.clone();
        std::thread::spawn(move || {
            match mur_channel::watch::watch_channels(&home, move |channel_id| {
                let _ = tx.send(channel_id);
            }) {
                Ok(w) => std::mem::forget(w),
                Err(e) => tracing::warn!("mobile channel watcher failed: {e:#}"),
            }
        });
    }

    let state = MobileState {
        mur_home,
        enroll_lock,
        chan_tx,
    };
    mur_daemon::supervise::spawn("mobile-server", move || {
        let state = state.clone();
        async move {
            if let Err(e) = run_server(state).await {
                tracing::error!("mobile-server error: {e:#}");
            }
        }
    });
}

async fn run_server(state: MobileState) -> Result<()> {
    let port = mur_core::mobile::mobile_port();
    let bind = mur_core::mobile::mobile_bind();
    let addr: std::net::SocketAddr = format!("{bind}:{port}")
        .parse()
        .with_context(|| format!("parse mobile bind {bind}:{port}"))?;

    let app = router(state);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind mobile server to {addr}"))?;
    tracing::info!("mobile-server listening on {addr}{MOBILE_WS_PATH}");
    axum::serve(listener, app).await?;
    Ok(())
}

/// Build the axum router for the mobile endpoint (shared by the server and tests).
fn router(state: MobileState) -> Router {
    Router::new()
        .route(MOBILE_WS_PATH, get(ws_handler))
        .with_state(state)
}

async fn ws_handler(State(state): State<MobileState>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: MobileState) {
    let home = state.mur_home.as_path();
    let mut session = Session::default();

    // 1. Sign-in. A refusal ends the connection.
    while session.phone(home).is_none() {
        let Some(txt) = recv_text(&mut socket).await else {
            return;
        };
        let reply = match serde_json::from_str::<ClientFrame>(&txt) {
            Ok(frame) => session.sign_in(home, &state.enroll_lock, frame).await,
            Err(_) => reject("expected a handshake"),
        };
        let refused = matches!(reply, ServerFrame::Rejected { .. });
        if send_frame(&mut socket, &reply).await.is_err() || refused {
            return;
        }
    }

    // 2. Application loop. Audio stream state is per-connection (one utterance
    //    at a time; a new AudioStreamStart resets the accumulator).
    let mut audio_buf: Vec<u8> = Vec::new();
    let mut chan_rx = state.chan_tx.subscribe();

    loop {
        let txt = tokio::select! {
            txt = recv_text(&mut socket) => {
                match txt {
                    Some(t) => t,
                    None => break,
                }
            }
            Ok(channel_id) = chan_rx.recv() => {
                let update = ServerFrame::Event {
                    name: "channel.updated".into(),
                    payload: json!({ "channel_id": channel_id }),
                };
                if !deliver(&mut socket, home, &mut session, &update).await {
                    break;
                }
                continue;
            }
        };
        let frame = match serde_json::from_str::<ClientFrame>(&txt) {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(error = %e, "mobile: bad client frame");
                continue;
            }
        };
        let Some(phone) = session.phone(home).cloned() else {
            let _ = send_frame(&mut socket, &reject("not paired")).await;
            break;
        };

        match frame {
            ClientFrame::Hello { .. }
            | ClientFrame::HelloInit { .. }
            | ClientFrame::HelloProof { .. }
            | ClientFrame::Resume { .. }
            | ClientFrame::ResumeProof { .. } => {
                // Handshake frames after pairing — ignore silently.
            }

            ClientFrame::Envelope { envelope } => match read_call(&phone, &envelope) {
                Err(why) => {
                    let _ = send_frame(&mut socket, &reject(why)).await;
                }
                // v4c: an authoritative HITL approval rides a signed envelope, so
                // the gate-releasing write only fires for a frame we proved came
                // from the paired device — never unsigned.
                Ok(PhoneRequest::AnswerHitl(params)) => {
                    if let Some((channel_id, hitl_id)) =
                        mur_core::mobile::respond_hitl_from_params(home, &params)
                    {
                        let ack = ServerFrame::Event {
                            name: "hitl.ack".to_string(),
                            payload: json!({ "hitl_id": hitl_id, "channel_id": channel_id }),
                        };
                        if !deliver(&mut socket, home, &mut session, &ack).await {
                            break;
                        }
                    }
                }
                Ok(PhoneRequest::Say { text, channel_id }) => {
                    if !handle_agent_turn(&mut socket, &state, &mut session, &text, channel_id)
                        .await
                    {
                        break;
                    }
                }
            },

            ClientFrame::AudioStreamStart { sample_rate } => {
                audio_buf.clear();
                tracing::debug!(sample_rate, "mobile: audio stream start");
            }

            ClientFrame::AudioChunk { data } => {
                match base64::engine::general_purpose::STANDARD.decode(&data) {
                    Ok(bytes) => audio_buf.extend_from_slice(&bytes),
                    Err(e) => tracing::warn!(error = %e, "mobile: bad audio chunk base64"),
                }
            }

            ClientFrame::ChannelQuery {
                op,
                channel_id,
                since_seq,
            } => {
                let payload = mur_core::mobile::channel_query(home, &op, channel_id, since_seq)
                    .unwrap_or_else(|e| {
                        tracing::warn!(error = %e, "mobile: channel_query failed");
                        serde_json::Value::Array(vec![])
                    });
                let data = ServerFrame::ChannelData { op, payload };
                if !deliver(&mut socket, home, &mut session, &data).await {
                    break;
                }
            }

            ClientFrame::AudioStreamEnd => {
                tracing::debug!(bytes = audio_buf.len(), "mobile: audio stream end → STT");
                let pcm = std::mem::take(&mut audio_buf);
                let stt_home = state.mur_home.clone();

                // STT: whisper.cpp (blocking) → authoritative transcript.
                let outcome = tokio::task::spawn_blocking(move || {
                    crate::stt_sink::transcribe(&stt_home, &pcm)
                })
                .await
                .unwrap_or(crate::stt_sink::SttOutcome::Empty);

                let transcript_text = match outcome {
                    crate::stt_sink::SttOutcome::Text(t) => t,
                    crate::stt_sink::SttOutcome::Empty => {
                        tracing::debug!("mobile: STT no speech; skipping turn");
                        continue;
                    }
                    crate::stt_sink::SttOutcome::ModelsMissing => {
                        // Honest feedback instead of a silent drop: tell the user
                        // how to install the voice model. The phone renders
                        // `mobile.reply` events as agent chat bubbles.
                        let agent = &phone.agent;
                        let hint = format!(
                            "語音模型尚未安裝。請在 Mac 上執行 `mur agent voice {agent} download`（約 1.4 GB），完成後重啟 daemon 再用語音對話。"
                        );
                        tracing::info!("mobile: STT models missing — sent install hint to phone");
                        mirror(home, agent, "mobile.reply", &json!({ "text": hint }));
                        let reply = ServerFrame::Event {
                            name: "mobile.reply".to_string(),
                            payload: json!({ "text": hint }),
                        };
                        if !deliver(&mut socket, home, &mut session, &reply).await {
                            break;
                        }
                        continue;
                    }
                };

                // Send whisper result to phone so it can override the on-device
                // SFSpeech partial transcript with the authoritative text.
                let transcript = ServerFrame::Transcript {
                    text: transcript_text.clone(),
                    is_final: true,
                };
                // Then dial the agent with that text.
                if !deliver(&mut socket, home, &mut session, &transcript).await
                    || !handle_agent_turn(&mut socket, &state, &mut session, &transcript_text, None)
                        .await
                {
                    break;
                }
            }
        }
    }
}

/// Dial the agent, mirror both sides, send reply + TTS audio to the phone.
/// Returns `false` if the connection is over (see [`deliver`]).
async fn handle_agent_turn(
    socket: &mut WebSocket,
    state: &MobileState,
    session: &mut Session,
    user_text: &str,
    channel_id: Option<String>,
) -> bool {
    let Some(agent) = session.phone(&state.mur_home).map(|p| p.agent.clone()) else {
        let _ = send_frame(socket, &reject("not paired")).await;
        return false;
    };
    let agent = agent.as_str();
    mirror(
        state.mur_home.as_path(),
        agent,
        "mobile.transcript",
        &json!({
            "role": "user",
            "text": user_text,
            "final": true,
        }),
    );

    let home = state.mur_home.clone();
    let agent_c = agent.to_string();
    let target = channel_id.clone();
    let mut params = mur_core::mobile::message_params(agent, user_text);
    let dialed = tokio::task::spawn_blocking(move || {
        mur_core::mobile::check_turn_channel(&home, target.as_deref())?;
        mur_core::mobile::name_conversation(&home, &agent_c, target.as_deref(), &mut params);
        dial_method(&home, &agent_c, "message/send", params, DialMode::Auto)
    })
    .await;

    let declined = matches!(&dialed, Ok(Ok(task)) if mur_core::mobile::task_declined(task));
    let reply_text = match dialed {
        Ok(Ok(value)) => extract_reply_text(&value),
        Ok(Err(e)) => format!("[error] {e}"),
        Err(e) => format!("[error] dial task: {e}"),
    };

    mirror(
        state.mur_home.as_path(),
        agent,
        "mobile.reply",
        &json!({ "text": reply_text }),
    );
    if !reply_text.starts_with("[error]") {
        mur_core::mobile::persist_mobile_exchange_into(
            state.mur_home.as_path(),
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
    if !deliver(socket, &state.mur_home, session, &reply).await {
        return false;
    }

    // TTS: synthesize reply and stream audio back (skipped if models absent).
    if !reply_text.starts_with("[error]") {
        let home = state.mur_home.clone();
        let text = reply_text.clone();
        if let Some((b64, sample_rate)) =
            tokio::task::spawn_blocking(move || crate::tts_sink::synthesize(&home, &text))
                .await
                .unwrap_or(None)
        {
            let audio = ServerFrame::AudioChunk {
                base64: b64,
                sample_rate,
                done: true,
            };
            return deliver(socket, &state.mur_home, session, &audio).await;
        }
    }
    true
}

/// Send something only a paired phone may see. `false` ends the connection: the
/// phone has been removed, which it is told, or it is gone.
async fn deliver(
    socket: &mut WebSocket,
    home: &Path,
    session: &mut Session,
    frame: &ServerFrame,
) -> bool {
    if session.phone(home).is_none() {
        let _ = send_frame(socket, &reject("not paired")).await;
        return false;
    }
    send_frame(socket, frame).await.is_ok()
}

// ── helpers ──────────────────────────────────────────────────────────────

async fn recv_text(socket: &mut WebSocket) -> Option<String> {
    while let Some(msg) = socket.recv().await {
        match msg {
            Ok(Message::Text(t)) => return Some(t.to_string()),
            Ok(Message::Close(_)) => return None,
            Ok(_) => continue, // ping/pong/binary
            Err(_) => return None,
        }
    }
    None
}

async fn send_frame(socket: &mut WebSocket, frame: &ServerFrame) -> Result<(), axum::Error> {
    let txt = serde_json::to_string(frame).unwrap_or_default();
    socket.send(Message::Text(txt.into())).await
}

/// Pull the agent's reply text out of a dialed A2A result (a `Task`).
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
    value.to_string()
}

/// Append a turn to the per-agent mirror log the Hub tails.
fn mirror(home: &Path, agent: &str, name: &str, payload: &Value) {
    let dir = home.join("agents").join(agent);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(error = %e, "mobile: mirror dir");
        return;
    }
    let line = json!({
        "ts": Utc::now().to_rfc3339(),
        "name": name,
        "payload": payload,
    })
    .to_string();
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("mobile-events.jsonl"))
    {
        Ok(mut f) => {
            let _ = writeln!(f, "{line}");
        }
        Err(e) => tracing::warn!(error = %e, "mobile: mirror write"),
    }
}

#[cfg(test)]
mod tests;
