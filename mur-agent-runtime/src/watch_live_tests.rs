//! Co-watching with the real model client and a server made for the test.

use super::*;

/// The real model client, with [`Fake`] for the rest.
struct RealModel {
    live: LiveWorld,
    fake: Fake,
}

#[async_trait::async_trait]
impl World for RealModel {
    async fn check(&self) -> Result<(), String> {
        Ok(())
    }
    async fn load(&self) -> Result<(), LocalMediaError> {
        self.live.load().await
    }
    async fn frame(&self) -> Result<Option<Vec<u8>>, String> {
        self.fake.frame().await
    }
    async fn describe(&self, png: Vec<u8>, prompt: &str) -> Result<String, LocalMediaError> {
        self.live.describe(png, prompt).await
    }
    async fn busy(&self, channel: &str) -> bool {
        self.fake.busy(channel).await
    }
    async fn say(&self, channel: &str, text: &str, id: &str) -> Result<(), String> {
        self.fake.say(channel, text, id).await
    }
}

/// Read one HTTP request from `conn`, with its body. Returns its first line.
async fn read_request(conn: &mut tokio::net::TcpStream) -> String {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    let mut conn = tokio::io::BufReader::new(conn);
    let mut length = 0;
    let mut first = String::new();
    conn.read_line(&mut first).await.unwrap();
    loop {
        let mut line = String::new();
        conn.read_line(&mut line).await.unwrap();
        let line = line.trim().to_ascii_lowercase();
        if line.is_empty() {
            break;
        }
        if let Some(n) = line.strip_prefix("content-length:") {
            length = n.trim().parse().unwrap();
        }
    }
    conn.read_exact(&mut vec![0; length]).await.unwrap();
    first
}

/// The model as [`LiveWorld::check`] leaves it: one that `entry` describes.
fn live_with(entry: &mur_common::model::ModelEntry) -> LiveWorld {
    let nowhere = PathBuf::from("/nonexistent");
    let identity = Arc::new(AgentIdentity::generate());
    let live = LiveWorld::new(nowhere.clone(), nowhere.clone(), "a".into(), identity, 1);
    *live.model.lock().unwrap() = Some(LocalMediaModel::from_entry("m", entry, &nowhere).unwrap());
    live
}

/// The same name can become a cloud model while a session runs.
#[tokio::test]
async fn a_model_that_moved_to_the_cloud_gets_no_more_frames() {
    use httpmock::prelude::*;
    use serde_json::json;
    let server = MockServer::start();
    let mut local = server.mock(|when, then| {
        when.method(POST).path("/api/show");
        then.status(200)
            .json_body(json!({ "details": {}, "capabilities": ["vision"] }));
    });
    let asked = server.mock(|when, then| {
        when.method(POST).path("/v1/chat/completions");
        then.status(200)
            .json_body(json!({ "choices": [{ "message": { "content": "a cat" } }] }));
    });
    let live = live_with(&mur_common::model::ModelEntry {
        provider: "ollama".into(),
        model: "seer".into(),
        base_url: Some(server.base_url()),
        ..Default::default()
    });
    live.load().await.unwrap();
    assert_eq!(live.describe(png(true), "?").await.unwrap(), "a cat");
    asked.assert_hits(2);

    local.delete();
    server.mock(|when, then| {
        when.method(POST).path("/api/show");
        then.status(200)
            .json_body(json!({ "remote_host": "https://ollama.com:443", "remote_model": "x" }));
    });
    for result in [
        live.describe(png(true), "?").await.map(drop),
        live.load().await,
    ] {
        assert!(
            matches!(result, Err(LocalMediaError::Refused { .. })),
            "{result:?}"
        );
    }
    asked.assert_hits(2);
}

/// The clock is only moved while the request waits for its answer, so the test
/// takes no real time.
#[tokio::test]
async fn a_first_answer_that_takes_35_seconds_still_leads_to_a_comment() {
    // A server that is busy may also be slow to answer the check.
    for slow in ["/chat/completions", "/api/version"] {
        first_answer_takes_35_seconds(slow).await;
    }
}

/// `slow`: the page that is slow the first time.
async fn first_answer_takes_35_seconds(slow: &'static str) {
    use tokio::io::AsyncWriteExt;
    use tokio::sync::Notify;
    const FIRST_ANSWER: Duration = Duration::from_secs(35);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (asked, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (server_asked, server_release) = (asked.clone(), release.clone());
    tokio::spawn(async move {
        let body = r#"{"choices":[{"message":{"content":"What a view"}}]}"#;
        let mut waited = false;
        loop {
            let (mut conn, _) = listener.accept().await.unwrap();
            let request = read_request(&mut conn).await;
            if request.contains(slow) && !std::mem::replace(&mut waited, true) {
                server_asked.notify_one();
                server_release.notified().await;
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            // The client may have given up.
            let _ = conn.write_all(format!("{head}{body}").as_bytes()).await;
            let _ = conn.shutdown().await;
        }
    });

    let entry = mur_common::model::ModelEntry {
        provider: "openai".into(),
        model: "seer".into(),
        base_url: Some(base_url),
        billing: Some(mur_common::model::BillingMode::Local),
        ..Default::default()
    };
    let world = RealModel {
        live: live_with(&entry),
        fake: Fake::new(&[true, false]),
    };
    let state = WatchState::default();
    state.start("chat".into(), DEFAULT_INTERVAL, "en".into());

    let clock = async {
        asked.notified().await;
        tokio::time::pause();
        tokio::time::advance(FIRST_ANSWER).await;
        tokio::time::resume();
        release.notify_one();
    };
    let (loaded, ()) = tokio::join!(tick(&state, &world), clock);
    loaded.unwrap();
    for _ in 0..2 {
        tick(&state, &world).await.unwrap();
    }
    let said = world.fake.said.lock().unwrap();
    assert_eq!(
        *said,
        [("chat".to_owned(), "What a view".to_owned())],
        "{slow}"
    );
}

/// It gets no picture, but the next frame is a new chance.
#[tokio::test]
async fn a_server_that_is_overloaded_once_does_not_end_the_session() {
    use httpmock::prelude::*;
    use serde_json::json;
    for status in [429, 500, 503] {
        let server = MockServer::start();
        let mut overloaded = server.mock(|when, then| {
            when.method(GET).path("/api/version");
            then.status(status);
        });
        let asked = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .json_body(json!({ "choices": [{ "message": { "content": "a cat" } }] }));
        });
        let world = RealModel {
            live: live_with(&mur_common::model::ModelEntry {
                provider: "openai".into(),
                model: "seer".into(),
                base_url: Some(server.url("/v1")),
                billing: Some(mur_common::model::BillingMode::Local),
                ..Default::default()
            }),
            fake: Fake::new(&[true, false, true]),
        };
        let state = started_in("en");
        tick(&state, &world).await.unwrap();
        assert!(tick(&state, &world).await.is_err(), "{status}");
        asked.assert_hits(0);
        assert_eq!(state.listening().unwrap().model, Model::Ready, "{status}");

        overloaded.delete();
        tick(&state, &world).await.unwrap();
        let said = world.fake.said.lock().unwrap();
        assert_eq!(*said, [("chat".to_owned(), "a cat".to_owned())]);
    }
}
