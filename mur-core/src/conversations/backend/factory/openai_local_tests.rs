//! `provider: openai` pointed at a keyless local runtime (oMLX, LM Studio,
//! vLLM). Only "no secret named + default env var unset + loopback endpoint"
//! goes keyless; every configuration that built before builds the same way.

use super::*;
use crate::conversations::backend::ChatRequest;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn openai_cfg(endpoint: Option<&str>) -> BackendConfig {
    BackendConfig {
        provider: "openai".into(),
        model: "Qwen3.5-4B-MLX-4bit".into(),
        endpoint: endpoint.map(Into::into),
        api_key_env: None,
        api_key_ref: None,
        timeout_secs: Some(5),
    }
}

fn clear_mock_env(envg: &mut mur_common::test_env::EnvGuard) {
    envg.unset_var("MUR_LLM_MOCK");
    envg.unset_var("MUR_OLLAMA_MOCK");
}

fn req() -> ChatRequest<'static> {
    ChatRequest {
        model: "Qwen3.5-4B-MLX-4bit",
        system: None,
        user: "hi",
        max_tokens: 16,
        temperature: None,
        stop: vec![],
        cache_system: false,
        cache_user_prefix: None,
    }
}

async fn chat_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": "ok"}}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        })))
        .mount(&server)
        .await;
    server
}

#[test]
fn loopback_without_a_key_builds() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    clear_mock_env(&mut envg);
    envg.unset_var("OPENAI_API_KEY");
    for ok in ["http://127.0.0.1:8000/v1", "http://localhost:1234/v1"] {
        assert!(build(&openai_cfg(Some(ok))).is_ok(), "{ok} must build");
    }
}

/// The keyless arm must not reach a remote host: an authless request there is
/// either a request to a stranger or a silent auth failure.
#[test]
fn remote_or_default_endpoint_without_a_key_still_errors() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    clear_mock_env(&mut envg);
    envg.unset_var("OPENAI_API_KEY");
    for cfg in [
        openai_cfg(None),
        openai_cfg(Some("https://api.openai.com/v1")),
        openai_cfg(Some("http://localhost.evil.test:8000/v1")),
    ] {
        let err = format!("{:#}", build(&cfg).err().expect("must still error"));
        assert!(err.contains("OPENAI_API_KEY"), "err was: {err}");
    }
}

/// A secret the user named is a promise the model needs it: if it does not
/// resolve that is a misconfiguration to report, even on loopback.
#[test]
fn named_secret_that_does_not_resolve_still_errors_on_loopback() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    clear_mock_env(&mut envg);
    envg.unset_var("MUR_TEST_UNSET_LOCAL_KEY");
    let mut cfg = openai_cfg(Some("http://127.0.0.1:8000/v1"));
    cfg.api_key_env = Some("MUR_TEST_UNSET_LOCAL_KEY".into());
    let err = format!("{:#}", build(&cfg).err().expect("must still error"));
    assert!(err.contains("MUR_TEST_UNSET_LOCAL_KEY"), "err was: {err}");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn keyless_loopback_sends_no_authorization_header() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    clear_mock_env(&mut envg);
    envg.unset_var("OPENAI_API_KEY");
    let server = chat_server().await;

    let b = build(&openai_cfg(Some(&format!("{}/v1", server.uri())))).unwrap();
    assert_eq!(b.generate(req()).await.unwrap().text, "ok");

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    assert!(
        !received[0].headers.contains_key("authorization"),
        "a placeholder credential would make a loopback gateway stop attaching its login"
    );
}

/// Unchanged behavior: a readable key is forwarded on loopback too, so a
/// local route that relied on it keeps working.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_readable_key_is_still_sent_on_loopback() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    clear_mock_env(&mut envg);
    envg.set_var("OPENAI_API_KEY", "sk-test-local");
    let server = chat_server().await;

    let b = build(&openai_cfg(Some(&format!("{}/v1", server.uri())))).unwrap();
    assert_eq!(b.generate(req()).await.unwrap().text, "ok");

    let received = server.received_requests().await.unwrap();
    assert_eq!(
        received[0].headers.get("authorization").unwrap(),
        "Bearer sk-test-local"
    );
}

/// Only an *unset* default env var goes keyless. A variable that is set but
/// unreadable is a broken setup to report, not a reason to drop the key.
#[cfg(unix)]
#[test]
fn unreadable_default_key_still_errors_on_loopback() {
    use std::os::unix::ffi::OsStrExt;
    let mut envg = mur_common::test_env::EnvGuard::hold();
    clear_mock_env(&mut envg);
    envg.set_var("OPENAI_API_KEY", std::ffi::OsStr::from_bytes(b"sk-\xff"));
    let err = format!(
        "{:#}",
        build(&openai_cfg(Some("http://127.0.0.1:8000/v1")))
            .err()
            .expect("must still error")
    );
    assert!(err.contains("OPENAI_API_KEY"), "err was: {err}");
}
