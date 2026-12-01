//! `provider: claude` — the Claude subscription routed through the loopback
//! `mur-model-gateway`. Same shape guarantees as the runtime's
//! `ClaudeClient` (issue #2679): no secret, loopback `/v1` only, and no
//! credential header on the wire.

use super::*;

fn claude_cfg(endpoint: Option<&str>) -> BackendConfig {
    BackendConfig {
        provider: "claude".into(),
        model: "claude-haiku-5-5".into(),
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

#[test]
fn claude_builds_without_any_api_key() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    clear_mock_env(&mut envg);
    envg.unset_var("ANTHROPIC_API_KEY");
    let b = build(&claude_cfg(Some("http://127.0.0.1:8088/v1"))).unwrap();
    assert_eq!(b.provider_name(), "anthropic");
}

#[test]
fn claude_rejects_a_secret() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    clear_mock_env(&mut envg);
    let mut by_env = claude_cfg(Some("http://127.0.0.1:8088/v1"));
    by_env.api_key_env = Some("ANTHROPIC_API_KEY".into());
    let mut by_ref = claude_cfg(Some("http://127.0.0.1:8088/v1"));
    by_ref.api_key_ref = Some("keychain:mur/anthropic".into());
    for cfg in [by_env, by_ref] {
        let err = format!("{:#}", build(&cfg).err().expect("secret must be refused"));
        assert!(err.contains("no secret"), "err was: {err}");
    }
}

#[test]
fn claude_requires_a_loopback_v1_endpoint() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    clear_mock_env(&mut envg);
    let missing = format!("{:#}", build(&claude_cfg(None)).err().unwrap());
    assert!(missing.contains("base_url"), "err was: {missing}");
    for bad in [
        "https://api.anthropic.com/v1",
        "http://192.168.1.2:8088/v1",
        "http://127.0.0.1:8088",
        "http://127.0.0.1:8088/codex/v1",
        "http://user@127.0.0.1:8088/v1",
    ] {
        assert!(
            build(&claude_cfg(Some(bad))).is_err(),
            "{bad} must be refused"
        );
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn claude_posts_messages_without_a_credential_header() {
    use crate::conversations::backend::ChatRequest;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let mut envg = mur_common::test_env::EnvGuard::hold();
    clear_mock_env(&mut envg);
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "content": [{"type": "text", "text": "ok"}],
            "usage": {"input_tokens": 1, "output_tokens": 1}
        })))
        .mount(&server)
        .await;

    let b = build(&claude_cfg(Some(&format!("{}/v1", server.uri())))).unwrap();
    let r = b
        .generate(ChatRequest {
            model: "claude-haiku-5-5",
            system: None,
            user: "hi",
            max_tokens: 16,
            temperature: None,
            stop: vec![],
            cache_system: false,
            cache_user_prefix: None,
        })
        .await
        .unwrap();
    assert_eq!(r.text, "ok");

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    assert!(
        !received[0].headers.contains_key("x-api-key"),
        "the gateway attaches the login; mur must not send a key"
    );
    assert!(!received[0].headers.contains_key("authorization"));
    assert!(received[0].headers.contains_key("anthropic-version"));
}
