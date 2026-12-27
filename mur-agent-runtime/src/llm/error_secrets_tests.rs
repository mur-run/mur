//! A server may repeat the key or the URL it was called with in its error.
//! No client may pass that on, and masking must not change how the error is
//! classified.

use super::anthropic::AnthropicClient;
use super::ollama::OllamaClient;
use super::openai::OpenAiClient;
use super::{LlmClient, LlmError, LlmRequest, RichMessage};
use serde_json::json;

const KEY: &str = "sk-test-0123456789";
const PATH_SECRET: &str = "tenant-secret-42";

/// The error of one call to each client, streamed and not, when the server
/// answers with `status` and `body`. Named, so that a failure says which.
async fn errors(status: u16, body: &str) -> Vec<(String, LlmError)> {
    let _serial = super::MOCK_SERVER_LOCK.lock().await;
    let server = httpmock::MockServer::start_async().await;
    server
        .mock_async(|when, then| {
            when.method(httpmock::Method::POST);
            then.status(status).body(body);
        })
        .await;
    let base = format!("{}/{PATH_SECRET}", server.base_url());
    let clients: [(&str, Box<dyn LlmClient>); 3] = [
        (
            "openai",
            Box::new(OpenAiClient::new(base.clone(), KEY.into(), "m".into())),
        ),
        (
            "anthropic",
            Box::new(AnthropicClient::new(base.clone(), KEY.into(), "m".into())),
        ),
        ("ollama", Box::new(OllamaClient::new(base, "m".into()))),
    ];
    let req = || LlmRequest {
        messages: vec![RichMessage::Text {
            role: "user".into(),
            content: "hi".into(),
        }],
        ..Default::default()
    };
    let mut out = Vec::new();
    for (name, client) in clients {
        out.push((name.into(), client.generate(req()).await.unwrap_err()));
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let streamed = client.generate_stream(req(), tx).await.unwrap_err();
        out.push((format!("{name} stream"), streamed));
    }
    out
}

#[tokio::test]
async fn an_error_reply_does_not_carry_the_key_or_the_url() {
    for status in [400, 401, 404, 302] {
        // Ollama sends no key, so only the URL is repeated to it.
        let plain = format!("no such route /{PATH_SECRET}/x");
        for (client, e) in errors(status, &plain).await {
            let shown = format!("{e} {e:?}");
            assert!(!shown.contains(PATH_SECRET), "{client} {status}: {shown}");
            assert!(shown.contains("no such route"), "{client}: {shown}");
        }
        let body = format!("bad key {KEY}");
        for (client, e) in errors(status, &body).await {
            if client.starts_with("ollama") {
                continue;
            }
            let shown = format!("{e} {e:?}");
            assert!(!shown.contains(KEY), "{client} {status}: {shown}");
            assert!(shown.contains("bad key"), "{client}: {shown}");
        }
    }
}

/// The class is read from the reply as sent. Masking first could cut or change
/// the JSON that says whether another model may be tried.
#[tokio::test]
async fn masking_keeps_the_error_class() {
    let long = "x".repeat(2000);
    let body = json!({"error": {
        "message": format!("key {KEY} {long}"),
        "code": "context_length_exceeded",
        "type": "permission_error",
    }})
    .to_string();
    for (client, e) in errors(400, &body).await {
        match client.split(' ').next().unwrap() {
            "openai" => assert!(matches!(e, LlmError::ContextExceeded(_)), "{e:?}"),
            "anthropic" => assert!(matches!(e, LlmError::PermissionDenied(400, _)), "{e:?}"),
            _ => assert!(matches!(e, LlmError::Rejected(400, _)), "{e:?}"),
        }
        if !client.starts_with("ollama") {
            assert!(!format!("{e:?}").contains(KEY), "{client}: {e:?}");
        }
    }
}

/// Anthropic can also report a failure inside a stream that began with 200.
/// The start of the message is what the task runner matches on to retry.
#[tokio::test]
async fn an_error_inside_a_stream_does_not_carry_the_key() {
    let event = json!({"type": "error", "error": {
        "type": "api_error", "message": format!("bad key {KEY}"),
    }});
    let errors = errors(200, &format!("data: {event}\n\n")).await;
    let (_, e) = errors
        .iter()
        .find(|(c, _)| c == "anthropic stream")
        .unwrap();
    let shown = format!("{e:?}");
    assert!(!shown.contains(KEY), "{shown}");
    assert!(shown.contains("bad key"), "{shown}");
    assert!(
        matches!(e, LlmError::InvalidResponse(m) if m.starts_with("empty streamed response")),
        "{shown}"
    );
}
