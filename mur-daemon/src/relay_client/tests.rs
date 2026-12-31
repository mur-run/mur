use super::*;
use mur_common::bridge::envelope::sign_payload;
use mur_common::identity::{AgentIdentity, encode_pubkey};
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{WebSocketStream, accept_async};

/// The relay's end of the Mac's connection. It forwards frames for phones the
/// way `mur-server` does, naming the phone connection each one belongs to.
struct Relay {
    ws: WebSocketStream<TcpStream>,
    home: TempDir,
    hello: Value,
}

impl Relay {
    async fn start() -> Self {
        let home = tempfile::tempdir().unwrap();
        AgentIdentity::generate()
            .save(&home.path().join("agents").join("mur"))
            .unwrap();
        mur_core::mobile::persist_mobile_exchange(home.path(), "mur", "q", "PRIVATE");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let mac = home.path().to_path_buf();
        tokio::spawn(async move {
            let (updates, _) = tokio::sync::broadcast::channel::<String>(8);
            let lock = tokio::sync::Mutex::new(());
            let _ = run_once(&mac, &url, "test", &updates, &lock).await;
        });
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        let first = ws.next().await.unwrap().unwrap();
        let hello = serde_json::from_str(first.to_text().unwrap()).unwrap();
        Self { ws, home, hello }
    }

    fn home(&self) -> &Path {
        self.home.path()
    }

    fn pair(&self) -> AgentIdentity {
        let id = AgentIdentity::generate();
        mur_core::mobile::add_paired_device(self.home(), &key_of(&id)).unwrap();
        id
    }

    async fn forward(&mut self, conn: Option<&str>, frame: &ClientFrame) {
        let mut wrapped = json!({ "type": "mobile_frame", "payload": frame });
        if let Some(conn) = conn {
            wrapped["conn"] = conn.into();
        }
        let text = Message::Text(wrapped.to_string().into());
        self.ws.send(text).await.unwrap();
    }

    /// The next frame for a phone: which connection it names, and the frame.
    async fn next(&mut self) -> (Option<String>, ServerFrame) {
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(5), self.ws.next())
                .await
                .expect("no answer from the Mac")
                .unwrap()
                .unwrap();
            let Message::Text(text) = msg else { continue };
            let v: Value = serde_json::from_str(&text).unwrap();
            if v["type"] == "mobile_frame" {
                let conn = v["conn"].as_str().map(str::to_string);
                return (conn, serde_json::from_value(v["payload"].clone()).unwrap());
            }
        }
    }

    async fn ask(&mut self, conn: &str, frame: &ClientFrame) -> ServerFrame {
        self.forward(Some(conn), frame).await;
        let (to, frame) = self.next().await;
        assert_eq!(
            to.as_deref(),
            Some(conn),
            "answer names its phone: {frame:?}"
        );
        frame
    }

    /// Sign phone `id` in on `conn` with the challenge handshake.
    async fn sign_in(&mut self, conn: &str, id: &AgentIdentity) {
        let resume = ClientFrame::Resume {
            pubkey: key_of(id),
            agent: "mur".to_string(),
        };
        let nonce = match self.ask(conn, &resume).await {
            ServerFrame::Challenge { nonce } => nonce,
            other => panic!("expected Challenge, got {other:?}"),
        };
        let envelope = sign_payload(nonce.into_bytes(), id, 1);
        let got = self.ask(conn, &ClientFrame::ResumeProof { envelope }).await;
        assert!(matches!(got, ServerFrame::Paired { .. }), "{got:?}");
    }
}

fn key_of(id: &AgentIdentity) -> String {
    encode_pubkey(&id.verifying_key())
}

fn channel_list() -> ClientFrame {
    ClientFrame::ChannelQuery {
        op: "list".to_string(),
        channel_id: None,
        since_seq: None,
    }
}

fn rejected(frame: &ServerFrame) -> bool {
    matches!(frame, ServerFrame::Rejected { .. })
}

#[tokio::test]
async fn a_signed_in_phone_reads_its_channels() {
    let mut relay = Relay::start().await;
    let phone = relay.pair();
    relay.sign_in("a", &phone).await;
    let got = relay.ask("a", &channel_list()).await;
    assert!(
        matches!(&got, ServerFrame::ChannelData { payload, .. } if payload.as_array().unwrap().len() == 1),
        "{got:?}"
    );
}

/// mur-server only links phones to a Mac that says it tells them apart.
#[tokio::test]
async fn the_mac_says_it_tells_phones_apart() {
    let relay = Relay::start().await;
    let caps = relay.hello["capabilities"].as_array().unwrap();
    assert!(caps.contains(&json!("mobile_conn")), "{caps:?}");
}

/// Naming a paired public key must not open a session (see the LAN test).
#[tokio::test]
async fn a_public_key_alone_never_signs_in() {
    let mut relay = Relay::start().await;
    let phone = relay.pair();
    let hello = ClientFrame::Hello {
        pubkey: key_of(&phone),
        token: "junk".to_string(),
        agent: "mur".to_string(),
    };
    let got = relay.ask("a", &hello).await;
    assert!(rejected(&got), "{got:?}");
    let got = relay.ask("a", &channel_list()).await;
    assert!(rejected(&got), "{got:?}");
}

/// The relay swaps phones on one Mac connection. The newcomer starts from
/// nothing, and the first phone has to sign in again if it comes back.
#[tokio::test]
async fn a_second_phone_does_not_inherit_the_session() {
    let mut relay = Relay::start().await;
    let phone = relay.pair();
    relay.sign_in("a", &phone).await;
    for conn in ["b", "a"] {
        let got = relay.ask(conn, &channel_list()).await;
        assert!(rejected(&got), "{conn}: {got:?}");
    }
    relay.sign_in("c", &phone).await;
    let got = relay.ask("c", &channel_list()).await;
    assert!(matches!(got, ServerFrame::ChannelData { .. }), "{got:?}");
}

/// Half a handshake does not carry over either.
#[tokio::test]
async fn a_challenge_belongs_to_the_connection_that_asked() {
    let mut relay = Relay::start().await;
    let phone = relay.pair();
    let resume = ClientFrame::Resume {
        pubkey: key_of(&phone),
        agent: "mur".to_string(),
    };
    let nonce = match relay.ask("a", &resume).await {
        ServerFrame::Challenge { nonce } => nonce,
        other => panic!("expected Challenge, got {other:?}"),
    };
    let envelope = sign_payload(nonce.into_bytes(), &phone, 1);
    let got = relay.ask("b", &ClientFrame::ResumeProof { envelope }).await;
    assert!(rejected(&got), "{got:?}");
}

/// A relay that does not name phone connections cannot be told apart from one
/// that has just swapped them, so nothing it forwards is accepted.
#[tokio::test]
async fn a_frame_that_names_no_connection_is_refused() {
    let mut relay = Relay::start().await;
    let phone = relay.pair();
    relay.sign_in("a", &phone).await;
    relay.forward(None, &channel_list()).await;
    let (_, got) = relay.next().await;
    assert!(rejected(&got), "{got:?}");
}

#[tokio::test]
async fn a_removed_phone_is_cut_off_at_its_next_frame() {
    let mut relay = Relay::start().await;
    let phone = relay.pair();
    relay.sign_in("a", &phone).await;
    mur_core::mobile::remove_paired_device(relay.home(), &key_of(&phone)).unwrap();
    let got = relay.ask("a", &channel_list()).await;
    assert!(rejected(&got), "{got:?}");
}

/// A signed frame counts only from the phone that opened the session, and only
/// for what a phone may ask.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_cannot_name_an_agent_method() {
    let mut relay = Relay::start().await;
    let agent = crate::fake_agent::start(relay.home(), "mur", "hi", || {});
    let (phone, other) = (relay.pair(), relay.pair());
    let call = |id: &AgentIdentity, method: &str| ClientFrame::Envelope {
        envelope: sign_payload(
            json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": {
                "agent": "mur",
                "message": { "role": "user", "parts": [{ "kind": "text", "text": "hello" }] },
            }})
            .to_string()
            .into_bytes(),
            id,
            1,
        ),
    };
    relay.sign_in("a", &phone).await;
    for method in ["secret/set", "model/set", "tools/call"] {
        let got = relay.ask("a", &call(&phone, method)).await;
        assert!(rejected(&got), "{method}: {got:?}");
    }
    let got = relay.ask("a", &call(&other, "message/send")).await;
    assert!(rejected(&got), "another phone's key: {got:?}");
    assert_eq!(agent.methods(), Vec::<String>::new());

    let got = relay.ask("a", &call(&phone, "message/send")).await;
    assert!(
        matches!(&got, ServerFrame::Event { payload, .. } if payload["text"] == "hi"),
        "{got:?}"
    );
    assert_eq!(agent.methods(), ["message/send"]);
}
