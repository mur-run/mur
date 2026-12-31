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

/// An OpenAI-compatible server reports the same failure as an `error` object
/// in place of a delta. Its message reaches the error, without the key.
#[tokio::test]
async fn an_error_inside_an_openai_stream_does_not_carry_the_key() {
    let chunk = json!({"error": {
        "type": "upstream_error", "message": format!("bad key {KEY} for {PATH_SECRET}"),
    }});
    let errors = errors(200, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
    let (_, e) = errors.iter().find(|(c, _)| c == "openai stream").unwrap();
    let shown = format!("{e:?}");
    assert!(!shown.contains(KEY), "{shown}");
    assert!(!shown.contains(PATH_SECRET), "{shown}");
    assert!(shown.contains("bad key"), "{shown}");
    assert!(
        matches!(e, LlmError::InvalidResponse(m) if m.starts_with("empty streamed response")),
        "{shown}"
    );
}

/// What `AnthropicClient` returns and logs, streamed or not, when the server
/// answers 200 with `body`.
async fn anthropic_on_200(body: &str, stream: bool) -> String {
    let _serial = super::MOCK_SERVER_LOCK.lock().await;
    let server = httpmock::MockServer::start_async().await;
    server
        .mock_async(|when, then| {
            when.method(httpmock::Method::POST);
            then.status(200).body(body);
        })
        .await;
    let base = format!("{}/{PATH_SECRET}", server.base_url());
    let client = AnthropicClient::new(base, KEY.into(), "m".into());
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(std::sync::Arc::new(log.reopen().unwrap()))
        .finish();
    let result = {
        let _guard = tracing::subscriber::set_default(subscriber);
        if stream {
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            client.generate_stream(LlmRequest::default(), tx).await
        } else {
            client.generate(LlmRequest::default()).await
        }
    };
    let logged = std::fs::read_to_string(log.path()).unwrap();
    let logged: Vec<_> = logged.lines().filter(|l| l.contains("anthropic")).collect();
    assert!(!logged.is_empty(), "nothing was logged");
    format!("{result:?}\n{}", logged.join("\n"))
}

fn assert_masked(shown: &str) {
    for secret in [KEY, PATH_SECRET] {
        assert!(!shown.contains(secret), "{shown}");
    }
    assert!(shown.contains("[redacted]"), "{shown}");
}

/// An empty stream is explained with the server's own field values.
#[tokio::test]
async fn an_empty_stream_does_not_carry_the_key() {
    for event in [
        json!({"type": "message_delta", "delta": {"stop_reason": KEY}}),
        json!({"type": "content_block_start", "content_block": {"type": KEY}}),
        json!({"type": "content_block_delta", "delta": {"type": KEY}}),
    ] {
        let shown = anthropic_on_200(&format!("data: {event}\n\n"), true).await;
        assert_masked(&shown);
        assert!(
            shown.starts_with("Err(InvalidResponse(\"empty streamed response"),
            "{shown}"
        );
    }
}

/// A refusal is logged, and one that follows some text is not an error at all.
#[tokio::test]
async fn a_refusal_does_not_carry_the_key() {
    let details = json!({"category": PATH_SECRET, "explanation": format!("no: {KEY}")});
    let body = json!({
        "content": [], "model": KEY, "stop_reason": "refusal", "stop_details": details,
    });
    let shown = anthropic_on_200(&body.to_string(), false).await;
    assert_masked(&shown);
    assert!(shown.contains("SafetyPolicyRejected"), "{shown}");

    let text =
        json!({"type": "content_block_delta", "delta": {"type": "text_delta", "text": "Hm"}});
    let refusal = json!({"type": "message_delta",
        "delta": {"stop_reason": "refusal", "stop_details": details}});
    for (body, want) in [
        (format!("data: {refusal}\n\n"), "SafetyPolicyRejected"),
        (format!("data: {text}\n\ndata: {refusal}\n\n"), "Refused"),
    ] {
        let shown = anthropic_on_200(&body, true).await;
        assert_masked(&shown);
        assert!(shown.contains(want), "{shown}");
    }
}
