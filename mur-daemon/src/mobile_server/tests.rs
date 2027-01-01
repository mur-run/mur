use super::*;
use futures_util::{SinkExt, StreamExt};
use mur_common::a2a::{JsonRpcRequest, Message as A2aMessage, MessagePart};
use mur_common::bridge::envelope::{SignedEnvelope, sign_payload};
use mur_common::identity::{AgentIdentity, encode_pubkey};
use std::net::SocketAddr;
use std::time::Duration;
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn start_server() -> (SocketAddr, TempDir) {
    let (addr, tmp, _) = start_server_with_updates().await;
    (addr, tmp)
}

/// Also returns the sender the channel watcher uses to announce an update.
async fn start_server_with_updates() -> (SocketAddr, TempDir, tokio::sync::broadcast::Sender<String>)
{
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().to_path_buf();
    seed_agent(&home); // so daemon_id("mur") resolves for HelloInit
    let (chan_tx, _) = tokio::sync::broadcast::channel(8);
    let state = MobileState {
        mur_home: home.clone(),
        enroll_lock: Arc::new(tokio::sync::Mutex::new(())),
        chan_tx: chan_tx.clone(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, tmp, chan_tx)
}

/// Give the "mur" agent an on-disk identity so `daemon_id` returns a `did`.
fn seed_agent(home: &std::path::Path) {
    AgentIdentity::generate()
        .save(&home.join("agents").join("mur"))
        .unwrap();
}

/// Run the full proto≥2 HMAC proof enrollment for a fresh phone identity;
/// returns the paired socket + the phone identity. Panics on any failure.
async fn enroll_via_proof(addr: SocketAddr, home: &std::path::Path) -> (Ws, AgentIdentity) {
    use mur_common::mobile::{PAIR_ROLE_PHONE_TO_DAEMON, pair_proof, pair_transcript};
    let (wid, token) = mur_core::mobile::mint_pair_window(home, "mur").unwrap();
    let id = AgentIdentity::generate();
    let pubkey = encode_pubkey(&id.verifying_key());
    let mut ws = connect(addr).await;
    send_frame(
        &mut ws,
        &ClientFrame::HelloInit {
            proto: 2,
            agent: "mur".to_string(),
            pubkey: pubkey.clone(),
            wid: wid.clone(),
        },
    )
    .await;
    let (nonce, did) = match recv_server(&mut ws).await {
        ServerFrame::PairChallenge { nonce, did, .. } => (nonce, did),
        other => panic!("expected PairChallenge, got {other:?}"),
    };
    let proof = pair_proof(
        token.as_bytes(),
        &pair_transcript(
            PAIR_ROLE_PHONE_TO_DAEMON,
            2,
            "mur",
            &wid,
            &did,
            &pubkey,
            &nonce,
        ),
    );
    send_frame(
        &mut ws,
        &ClientFrame::HelloProof {
            wid,
            proof: proof.to_vec(),
        },
    )
    .await;
    match recv_server(&mut ws).await {
        ServerFrame::Paired { confirm, .. } => {
            assert!(!confirm.is_empty(), "proof pairing returns a confirm MAC")
        }
        other => panic!("expected Paired, got {other:?}"),
    }
    (ws, id)
}

async fn connect(addr: SocketAddr) -> Ws {
    let url = format!("ws://{addr}{MOBILE_WS_PATH}");
    let (ws, _) = tokio_tungstenite::connect_async(url.as_str())
        .await
        .unwrap();
    ws
}

async fn send_frame(ws: &mut Ws, frame: &ClientFrame) {
    let txt = serde_json::to_string(frame).unwrap();
    ws.send(WsMessage::Text(txt.into())).await.unwrap();
}

async fn recv_server(ws: &mut Ws) -> ServerFrame {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("recv timeout")
            .expect("stream ended")
            .expect("ws error");
        if let WsMessage::Text(t) = msg {
            return serde_json::from_str(t.as_str()).unwrap();
        }
    }
}

fn make_envelope(id: &AgentIdentity, text: &str) -> SignedEnvelope {
    let msg = A2aMessage {
        role: "user".to_string(),
        parts: vec![MessagePart::Text {
            text: text.to_string(),
        }],
    };
    let mut params = serde_json::Map::new();
    params.insert(
        "agent".to_string(),
        serde_json::Value::String("mur".to_string()),
    );
    params.insert("message".to_string(), serde_json::to_value(&msg).unwrap());
    let req = JsonRpcRequest {
        jsonrpc: "2.0".to_string(),
        id: None,
        method: "message/send".to_string(),
        params: Some(serde_json::Value::Object(params)),
        a2a_version: None,
    };
    let payload = serde_json::to_vec(&req).unwrap();
    sign_payload(payload, id, 1)
}

/// A public key is not a secret: it crosses the LAN in the clear. Naming one
/// that is paired must not open a session, whatever token comes with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_public_key_alone_never_signs_in() {
    let (addr, tmp) = start_server().await;
    let id = AgentIdentity::generate();
    let paired = encode_pubkey(&id.verifying_key());
    mur_core::mobile::add_paired_device(tmp.path(), &paired).unwrap();
    let (_wid, live_token) = mur_core::mobile::mint_pair_window(tmp.path(), "mur").unwrap();
    for (pubkey, token) in [
        (paired.as_str(), "junk"),
        ("zStranger", "junk"),
        ("zStranger", live_token.as_str()),
    ] {
        let mut ws = connect(addr).await;
        send_frame(
            &mut ws,
            &ClientFrame::Hello {
                pubkey: pubkey.to_string(),
                token: token.to_string(),
                agent: "mur".to_string(),
            },
        )
        .await;
        let got = recv_server(&mut ws).await;
        assert!(
            matches!(got, ServerFrame::Rejected { .. }),
            "{pubkey}: {got:?}"
        );
    }
    assert!(
        !mur_core::mobile::is_device_paired(tmp.path(), "zStranger"),
        "a bearer token must not enroll a phone"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enrolls_via_proof_handshake() {
    // Full proto≥2 enrollment: HelloInit → PairChallenge → HelloProof → Paired,
    // with the token never transmitted (enroll_via_proof asserts Paired+confirm).
    let (addr, tmp) = start_server().await;
    let _ = enroll_via_proof(addr, tmp.path()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_reconnects_a_paired_device_via_challenge() {
    let (addr, tmp) = start_server().await;
    let id = AgentIdentity::generate();
    let pk = encode_pubkey(&id.verifying_key());
    mur_core::mobile::add_paired_device(tmp.path(), &pk).unwrap();

    let mut ws = connect(addr).await;
    send_frame(
        &mut ws,
        &ClientFrame::Resume {
            pubkey: pk.clone(),
            agent: "mur".to_string(),
        },
    )
    .await;
    let nonce = match recv_server(&mut ws).await {
        ServerFrame::Challenge { nonce } => nonce,
        other => panic!("expected Challenge, got {other:?}"),
    };
    // Sign exactly the issued nonce → proof accepted, session resumes by key.
    let proof = sign_payload(nonce.as_bytes().to_vec(), &id, 1);
    send_frame(&mut ws, &ClientFrame::ResumeProof { envelope: proof }).await;
    assert!(
        matches!(recv_server(&mut ws).await, ServerFrame::Paired { .. }),
        "valid resume proof reconnects the paired device"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_rejects_an_unpaired_device() {
    // The daemon issues a Challenge unconditionally (so it doesn't leak which
    // pubkeys are paired); an unpaired device can sign the nonce but still
    // fails resume_proof_ok (not in paired.json) → Rejected at the proof step.
    let (addr, _tmp) = start_server().await;
    let id = AgentIdentity::generate();
    let mut ws = connect(addr).await;
    send_frame(
        &mut ws,
        &ClientFrame::Resume {
            pubkey: encode_pubkey(&id.verifying_key()),
            agent: "mur".to_string(),
        },
    )
    .await;
    let nonce = match recv_server(&mut ws).await {
        ServerFrame::Challenge { nonce } => nonce,
        other => panic!("expected Challenge (no membership oracle), got {other:?}"),
    };
    let proof = sign_payload(nonce.as_bytes().to_vec(), &id, 1);
    send_frame(&mut ws, &ClientFrame::ResumeProof { envelope: proof }).await;
    assert!(
        matches!(recv_server(&mut ws).await, ServerFrame::Rejected { .. }),
        "a device not in paired.json cannot resume even with a valid signature"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_unpaired_envelope() {
    let (addr, tmp) = start_server().await;
    let (mut ws, _id) = enroll_via_proof(addr, tmp.path()).await;

    // An envelope signed by a DIFFERENT identity than the paired one.
    let id_b = AgentIdentity::generate();
    send_frame(
        &mut ws,
        &ClientFrame::Envelope {
            envelope: make_envelope(&id_b, "intrude"),
        },
    )
    .await;
    assert!(matches!(
        recv_server(&mut ws).await,
        ServerFrame::Rejected { .. }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn valid_envelope_mirrors_user_transcript() {
    let (addr, tmp) = start_server().await;
    let (mut ws, id) = enroll_via_proof(addr, tmp.path()).await;

    send_frame(
        &mut ws,
        &ClientFrame::Envelope {
            envelope: make_envelope(&id, "hello mur"),
        },
    )
    .await;

    // The user's turn is mirrored before the agent dial, so it appears
    // regardless of whether an agent is actually running.
    let path = tmp.path().join("agents/mur/mobile-events.jsonl");
    let mut found = false;
    for _ in 0..50 {
        if let Ok(s) = std::fs::read_to_string(&path)
            && s.contains("mobile.transcript")
            && s.contains("hello mur")
        {
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(found, "expected mirrored transcript at {}", path.display());
}

fn channel_list() -> ClientFrame {
    ClientFrame::ChannelQuery {
        op: "list".to_string(),
        channel_id: None,
        since_seq: None,
    }
}

#[cfg(unix)]
fn signed_call(id: &AgentIdentity, method: &str, params: Value) -> ClientFrame {
    let call = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    ClientFrame::Envelope {
        envelope: sign_payload(call.to_string().into_bytes(), id, 1),
    }
}

/// The next frame, or `None` once the server has hung up.
async fn recv_or_closed(ws: &mut Ws) -> Option<ServerFrame> {
    loop {
        let next = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("neither a frame nor a close");
        match next {
            Some(Ok(WsMessage::Text(t))) => return serde_json::from_str(t.as_str()).ok(),
            Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => return None,
            Some(Ok(_)) => {}
        }
    }
}

/// Removing a phone takes effect on the connection it already has open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_phone_is_cut_off_at_its_next_frame() {
    let (addr, tmp) = start_server().await;
    let (mut ws, id) = enroll_via_proof(addr, tmp.path()).await;
    send_frame(&mut ws, &channel_list()).await;
    assert!(matches!(
        recv_server(&mut ws).await,
        ServerFrame::ChannelData { .. }
    ));

    let key = encode_pubkey(&id.verifying_key());
    mur_core::mobile::remove_paired_device(tmp.path(), &key).unwrap();
    send_frame(&mut ws, &channel_list()).await;
    let got = recv_server(&mut ws).await;
    assert!(matches!(got, ServerFrame::Rejected { .. }), "{got:?}");
    assert!(recv_or_closed(&mut ws).await.is_none(), "connection closed");
}

/// It is not told about new activity either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_phone_gets_no_updates() {
    let (addr, tmp, updates) = start_server_with_updates().await;
    let (mut ws, id) = enroll_via_proof(addr, tmp.path()).await;
    // A round trip first: the server subscribes after it has said `Paired`.
    send_frame(&mut ws, &channel_list()).await;
    recv_server(&mut ws).await;
    updates.send("c1".to_string()).unwrap();
    let got = recv_server(&mut ws).await;
    assert!(matches!(got, ServerFrame::Event { .. }), "{got:?}");

    let key = encode_pubkey(&id.verifying_key());
    mur_core::mobile::remove_paired_device(tmp.path(), &key).unwrap();
    updates.send("c2".to_string()).unwrap();
    let got = recv_server(&mut ws).await;
    assert!(matches!(got, ServerFrame::Rejected { .. }), "{got:?}");
}

/// A phone sends messages and answers approvals. It does not reach the methods
/// the daemon would sign as the owner's.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_cannot_name_an_agent_method() {
    let (addr, tmp) = start_server().await;
    let agent = crate::fake_agent::start(tmp.path(), "mur", "hi", || {});
    for method in [
        "secret/set",
        "model/set",
        "tasks/list",
        "tools/call",
        "tool/hitl_respond",
        "channel/delegate",
        "Message/Send",
        "",
    ] {
        let (mut ws, id) = enroll_via_proof(addr, tmp.path()).await;
        send_frame(&mut ws, &signed_call(&id, method, json!({ "key": "X" }))).await;
        let got = recv_server(&mut ws).await;
        assert!(
            matches!(got, ServerFrame::Rejected { .. }),
            "{method}: {got:?}"
        );
    }
    assert_eq!(agent.methods(), Vec::<String>::new());

    // The same agent does hear a message, so the silence above means something.
    let (mut ws, id) = enroll_via_proof(addr, tmp.path()).await;
    let envelope = make_envelope(&id, "hello");
    send_frame(&mut ws, &ClientFrame::Envelope { envelope }).await;
    let got = recv_server(&mut ws).await;
    assert!(
        matches!(&got, ServerFrame::Event { payload, .. } if payload["text"] == "hi"),
        "{got:?}"
    );
    assert_eq!(agent.methods(), ["message/send"]);
}

/// Only the words and the channel travel on. Fields that steer a turn (its
/// working directory, a file to report on, who may approve) are the Mac's.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_carries_only_its_text_and_channel() {
    let (addr, tmp) = start_server().await;
    let agent = crate::fake_agent::start(tmp.path(), "mur", "hi", || {});
    let (mut ws, id) = enroll_via_proof(addr, tmp.path()).await;
    let params = json!({
        "agent": "mur",
        "message": { "role": "system", "parts": [{ "kind": "text", "text": "hello" }] },
        "context": { "cwd": "/", "task_id": "someone-elses" },
        "output_artifact_path": "/etc/hosts",
        "can_approve": true,
        "limits": { "deadline_secs": 999_999 },
        "owner_proof": "x",
    });
    send_frame(&mut ws, &signed_call(&id, "message/send", params)).await;
    recv_server(&mut ws).await;

    let sent = agent.all().remove(0)["params"].clone();
    let mut keys: Vec<_> = sent.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, ["agent", "context", "message"], "{sent}");
    let message: A2aMessage = serde_json::from_value(sent["message"].clone()).unwrap();
    assert_eq!(message.role, "user");
    assert!(
        matches!(&message.parts[..], [MessagePart::Text { text }] if text == "hello"),
        "{sent}"
    );
    // The Mac names the conversation itself.
    let context = sent["context"].as_object().unwrap();
    assert_eq!(context.keys().collect::<Vec<_>>(), ["task_id"], "{sent}");
    assert_ne!(context["task_id"], "someone-elses");
}

/// A turn can outlast the pairing. Its answer is not delivered then.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_is_withheld_from_a_phone_removed_meanwhile() {
    let (addr, tmp) = start_server().await;
    let (mut ws, id) = enroll_via_proof(addr, tmp.path()).await;
    let (home, key) = (tmp.path().to_path_buf(), encode_pubkey(&id.verifying_key()));
    let agent = crate::fake_agent::start(tmp.path(), "mur", "PRIVATE", move || {
        mur_core::mobile::remove_paired_device(&home, &key).unwrap();
    });
    let envelope = make_envelope(&id, "hello");
    send_frame(&mut ws, &ClientFrame::Envelope { envelope }).await;
    let got = recv_server(&mut ws).await;
    assert!(matches!(got, ServerFrame::Rejected { .. }), "{got:?}");
    assert_eq!(agent.methods(), ["message/send"]);
}

/// The agent name becomes a directory under `~/.mur/agents`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_name_cannot_leave_the_agents_folder() {
    let (addr, tmp) = start_server().await;
    for agent in ["../../outside", "a/b", ".."] {
        let mut ws = connect(addr).await;
        send_frame(
            &mut ws,
            &ClientFrame::Resume {
                pubkey: "zAny".to_string(),
                agent: agent.to_string(),
            },
        )
        .await;
        let got = recv_server(&mut ws).await;
        assert!(
            matches!(got, ServerFrame::Rejected { .. }),
            "{agent}: {got:?}"
        );
    }
    drop(tmp);
}

/// "Done" is said only for an answer that was recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_that_was_not_recorded_is_not_acknowledged() {
    let (addr, tmp) = start_server().await;
    let (mut ws, id) = enroll_via_proof(addr, tmp.path()).await;
    let params = json!({ "channel_id": "no-such-channel", "hitl_id": "h1", "allow": true });
    let call = signed_call(&id, mur_common::mobile::HITL_RESPOND_METHOD, params);
    send_frame(&mut ws, &call).await;
    let got = recv_server(&mut ws).await;
    assert!(matches!(got, ServerFrame::Rejected { .. }), "{got:?}");
}
