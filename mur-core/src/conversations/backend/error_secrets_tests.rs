//! No backend may pass on the key, or the secrets in its endpoint URL.

use super::anthropic::AnthropicBackend;
use super::gemini::GeminiBackend;
use super::openai::OpenAIBackend;
use super::{BackendError, ChatBackend, ChatRequest};
use futures::StreamExt;
use std::time::Duration;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "sk-test-0123456789";
const PATH_SECRET: &str = "tenant-secret-42";
const TIMEOUT: Duration = Duration::from_secs(5);

fn req() -> ChatRequest<'static> {
    ChatRequest {
        model: "m",
        system: None,
        user: "hi",
        max_tokens: 16,
        temperature: None,
        stop: vec![],
        cache_system: false,
        cache_user_prefix: None,
    }
}

fn backends(origin: &str) -> [Box<dyn ChatBackend>; 3] {
    let endpoint = format!("{origin}/{PATH_SECRET}");
    [
        Box::new(AnthropicBackend::new(&endpoint, KEY, TIMEOUT)),
        Box::new(OpenAIBackend::new(&endpoint, KEY, TIMEOUT)),
        Box::new(GeminiBackend::new(&endpoint, KEY, TIMEOUT)),
    ]
}

async fn server(status: u16, body: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(status).set_body_string(body))
        .mount(&server)
        .await;
    server
}

/// `e` as a log line shows it, checked for both secrets.
fn shown(name: &str, e: &anyhow::Error) -> String {
    let shown = format!("{e:#} {e:?}");
    for secret in [KEY, PATH_SECRET] {
        assert!(!shown.contains(secret), "{name}: {shown}");
    }
    shown
}

#[tokio::test]
async fn an_error_reply_is_masked() {
    let text = format!("bad key {KEY} at /{PATH_SECRET}/x");
    let json = serde_json::json!({"error": {"type": "bad", "message": text}}).to_string();
    for body in [text.as_str(), json.as_str()] {
        let server = server(400, body).await;
        for b in backends(&server.uri()) {
            let e = b.generate(req()).await.unwrap_err();
            assert!(shown(b.provider_name(), &e).contains("bad key"), "{e:#}");
        }
        let [anthropic, ..] = backends(&server.uri());
        let e = anthropic.generate_stream(req()).await.err().unwrap();
        assert!(shown("anthropic stream", &e).contains("bad key"), "{e:#}");
    }
}

/// Already the case: reqwest names neither the URL nor the value at fault.
/// Its cause does quote the value, so it must not be added to the message.
#[tokio::test]
async fn an_unexpected_reply_is_masked() {
    let body = serde_json::json!({"content": KEY, "choices": KEY, "candidates": KEY}).to_string();
    let server = server(200, &body).await;
    for b in backends(&server.uri()) {
        let e = b.generate(req()).await.unwrap_err();
        assert!(shown(b.provider_name(), &e).contains("json parse"), "{e:#}");
    }
}

#[tokio::test]
async fn a_bad_stream_event_is_masked() {
    let server = server(200, &format!("data: bad key {KEY}\n\n")).await;
    let [anthropic, ..] = backends(&server.uri());
    let mut stream = anthropic.generate_stream(req()).await.unwrap();
    let e = stream.next().await.unwrap().unwrap_err();
    assert!(shown("anthropic stream", &e).contains("bad key"), "{e:#}");
    assert!(
        matches!(
            e.downcast_ref::<BackendError>(),
            Some(BackendError::BadResponse { .. })
        ),
        "{e:?}"
    );
}

/// A refused connection names the server, not the rest of its URL. The retry
/// policy still has to see that it was a connection failure.
#[tokio::test]
async fn a_network_error_names_only_the_origin() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    for b in backends(&origin) {
        let e = b.generate(req()).await.unwrap_err();
        assert!(shown(b.provider_name(), &e).contains(&origin), "{e:#}");
        assert!(
            matches!(
                e.downcast_ref::<BackendError>(),
                Some(BackendError::Network { source, .. }) if source.is_connect()
            ),
            "{e:?}"
        );
    }
}

/// A redirect that is not followed names its target, which the server chose.
#[tokio::test]
async fn a_refused_redirect_is_masked() {
    let server = MockServer::start().await;
    let target = format!("https://{KEY}.example.org/login");
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", target))
        .mount(&server)
        .await;
    for b in backends(&server.uri()) {
        let e = b.generate(req()).await.unwrap_err();
        let shown = shown(b.provider_name(), &e);
        assert!(shown.contains(".example.org/login"), "{shown}");
    }
    let [anthropic, ..] = backends(&server.uri());
    let e = anthropic.generate_stream(req()).await.err().unwrap();
    shown("anthropic stream", &e);
}
