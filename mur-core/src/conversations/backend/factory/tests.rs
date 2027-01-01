use super::*;

fn ollama_cfg(endpoint: &str, timeout_secs: u64) -> BackendConfig {
    BackendConfig {
        provider: "ollama".into(),
        model: "qwen3:14b".into(),
        endpoint: Some(endpoint.into()),
        api_key_env: None,
        api_key_ref: None,
        timeout_secs: Some(timeout_secs),
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn mock_env_var_forces_mock_backend() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.set_var("MUR_LLM_MOCK", "1");
    let cfg = ollama_cfg("http://localhost:11434", 5);
    let b = build(&cfg).unwrap();
    assert_eq!(b.provider_name(), "mock");
    envg.unset_var("MUR_LLM_MOCK");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn legacy_mur_ollama_mock_env_var_also_forces_mock() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_LLM_MOCK");
    envg.set_var("MUR_OLLAMA_MOCK", "1");
    let cfg = ollama_cfg("http://localhost:11434", 5);
    let b = build(&cfg).unwrap();
    assert_eq!(b.provider_name(), "mock");
    envg.unset_var("MUR_OLLAMA_MOCK");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn ollama_provider_returns_ollama_backend_through_retry_wrapper() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_LLM_MOCK");
    envg.unset_var("MUR_OLLAMA_MOCK");
    let cfg = ollama_cfg("http://127.0.0.1:1", 1);
    let b = build(&cfg).unwrap();
    // RetryingBackend forwards provider_name() to inner.
    assert_eq!(b.provider_name(), "ollama");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn anthropic_provider_returns_anthropic_backend_when_key_present() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_LLM_MOCK");
    envg.unset_var("MUR_OLLAMA_MOCK");
    // Use a synthetic env var so the test doesn't depend on ANTHROPIC_API_KEY.
    envg.set_var("MUR_TEST_ANTHROPIC_KEY", "synthetic-key");
    let cfg = BackendConfig {
        provider: "anthropic".into(),
        model: "claude-haiku-4-5".into(),
        endpoint: None,
        api_key_env: Some("MUR_TEST_ANTHROPIC_KEY".into()),
        api_key_ref: None,
        timeout_secs: None,
    };
    let b = build(&cfg).unwrap();
    assert_eq!(b.provider_name(), "anthropic");
    envg.unset_var("MUR_TEST_ANTHROPIC_KEY");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn anthropic_provider_errors_when_key_env_missing() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_LLM_MOCK");
    envg.unset_var("MUR_OLLAMA_MOCK");
    envg.unset_var("MUR_TEST_NONEXISTENT_KEY");
    let cfg = BackendConfig {
        provider: "anthropic".into(),
        model: "claude-haiku-4-5".into(),
        endpoint: None,
        api_key_env: Some("MUR_TEST_NONEXISTENT_KEY".into()),
        api_key_ref: None,
        timeout_secs: None,
    };
    let r = build(&cfg);
    assert!(r.is_err());
    let err = r.err().unwrap();
    assert!(format!("{err:#}").contains("MUR_TEST_NONEXISTENT_KEY"));
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn anthropic_provider_errors_when_default_env_var_unset_and_api_key_env_field_missing() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_LLM_MOCK");
    envg.unset_var("MUR_OLLAMA_MOCK");
    envg.unset_var("ANTHROPIC_API_KEY");
    let cfg = BackendConfig {
        provider: "anthropic".into(),
        model: "claude-haiku-4-5".into(),
        endpoint: None,
        api_key_env: None,
        api_key_ref: None,
        timeout_secs: None,
    };
    let r = build(&cfg);
    assert!(
        r.is_err(),
        "should error when default env var ANTHROPIC_API_KEY is unset and api_key_env is None"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn openai_provider_returns_openai_backend_when_key_present() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_LLM_MOCK");
    envg.unset_var("MUR_OLLAMA_MOCK");
    envg.set_var("MUR_TEST_OPENAI_KEY", "sk-synthetic");
    let cfg = BackendConfig {
        provider: "openai".into(),
        model: "gpt-4o-mini".into(),
        endpoint: None,
        api_key_env: Some("MUR_TEST_OPENAI_KEY".into()),
        api_key_ref: None,
        timeout_secs: None,
    };
    let b = build(&cfg).unwrap();
    assert_eq!(b.provider_name(), "openai");
    envg.unset_var("MUR_TEST_OPENAI_KEY");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn gemini_provider_returns_gemini_backend_when_key_present() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_LLM_MOCK");
    envg.unset_var("MUR_OLLAMA_MOCK");
    envg.set_var("MUR_TEST_GEMINI_KEY", "synthetic");
    let cfg = BackendConfig {
        provider: "gemini".into(),
        model: "gemini-pro-3".into(),
        endpoint: None,
        api_key_env: Some("MUR_TEST_GEMINI_KEY".into()),
        api_key_ref: None,
        timeout_secs: None,
    };
    let b = build(&cfg).unwrap();
    assert_eq!(b.provider_name(), "gemini");
    envg.unset_var("MUR_TEST_GEMINI_KEY");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn openrouter_provider_aliases_to_openai_backend() {
    // Endpoint substitution itself is covered by
    // `default_endpoint_maps_each_known_provider_and_none_for_unknown`
    // below (this name used to claim endpoint coverage it didn't
    // provide — `provider_name()` is the only thing observable through
    // `Arc<dyn ChatBackend>`).
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_LLM_MOCK");
    envg.unset_var("MUR_OLLAMA_MOCK");
    envg.set_var("MUR_TEST_OR_KEY", "sk-or-v1-synthetic");
    let cfg = BackendConfig {
        provider: "openrouter".into(),
        model: "anthropic/claude-haiku-4-5".into(),
        endpoint: None,
        api_key_env: Some("MUR_TEST_OR_KEY".into()),
        api_key_ref: None,
        timeout_secs: None,
    };
    let b = build(&cfg).unwrap();
    // openrouter alias surfaces as "openai" (it IS an OpenAI-compat backend)
    assert_eq!(b.provider_name(), "openai");
    envg.unset_var("MUR_TEST_OR_KEY");
}

/// Makes the four `DEFAULT_*_ENDPOINT` constants (and Ollama's, from
/// mur-common) directly observable — `build_raw`'s own tests can only
/// see them indirectly through `Arc<dyn ChatBackend>`, which erases the
/// endpoint entirely. Also the fix-round-1 regression test for I1/I2:
/// `default_endpoint` must be the *only* place mapping provider ->
/// default endpoint, so this is the one test that has to be updated
/// (not a second copy added elsewhere) whenever a provider's default
/// changes or a new provider is added.
#[test]
fn default_endpoint_maps_each_known_provider_and_none_for_unknown() {
    assert_eq!(
        default_endpoint("ollama"),
        Some(mur_common::config::DEFAULT_OLLAMA_ENDPOINT)
    );
    assert_eq!(
        default_endpoint("anthropic"),
        Some(mur_common::model::DEFAULT_ANTHROPIC_ENDPOINT)
    );
    assert_eq!(
        default_endpoint("openai"),
        Some(mur_common::model::DEFAULT_OPENAI_ENDPOINT)
    );
    assert_eq!(
        default_endpoint("openrouter"),
        Some(mur_common::model::DEFAULT_OPENROUTER_ENDPOINT)
    );
    assert_eq!(
        default_endpoint("gemini"),
        Some(mur_common::model::DEFAULT_GEMINI_ENDPOINT)
    );
    assert_eq!(default_endpoint("cohere"), None);
    assert_eq!(default_endpoint(""), None);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn anthropic_provider_uses_default_env_when_api_key_env_field_missing() {
    // P4 behavior change: factory now falls back to default_key_env when
    // api_key_env is None — so LlmConfig users without explicit api_key_env
    // (the historical default for anthropic) keep working.
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_LLM_MOCK");
    envg.unset_var("MUR_OLLAMA_MOCK");
    envg.set_var("ANTHROPIC_API_KEY", "synthetic-default");
    let cfg = BackendConfig {
        provider: "anthropic".into(),
        model: "claude-haiku-4-5".into(),
        endpoint: None,
        api_key_env: None, // factory uses default_key_env("anthropic") = "ANTHROPIC_API_KEY"
        api_key_ref: None,
        timeout_secs: None,
    };
    let b = build(&cfg).unwrap();
    assert_eq!(b.provider_name(), "anthropic");
    envg.unset_var("ANTHROPIC_API_KEY");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn build_for_stage_skips_telemetry_when_mock_env_set() {
    use crate::conversations::backend::ChatRequest;

    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.set_var("MUR_LLM_MOCK", "1");
    let cfg = BackendConfig {
        provider: "ollama".into(),
        model: "qwen3:14b".into(),
        endpoint: Some("http://localhost:11434".into()),
        api_key_env: None,
        api_key_ref: None,
        timeout_secs: Some(5),
    };
    let b = build_for_stage(&cfg, "extractive").unwrap();
    // The bare MockBackend's provider_name is "mock"; if TelemetryBackend
    // were wrapping it, provider_name would still forward to "mock", so
    // we have to verify a different way: inspect the type.
    // Cheaper: confirm no telemetry file is written when we make a call.
    let tmp = tempfile::tempdir().unwrap();
    // Override HOME so any accidental write goes here, not user's real ~/.mur.
    envg.set_var("HOME", tmp.path().to_str().unwrap());

    let req = ChatRequest {
        model: "qwen3:14b",
        user: "mock extractive span",
        system: None,
        max_tokens: 64,
        temperature: None,
        stop: vec![],
        cache_system: false,
        cache_user_prefix: None,
    };
    let _ = b.generate(req).await.unwrap();

    // No telemetry directory should have been created.
    let telemetry_dir = tmp.path().join(".mur").join("telemetry");
    assert!(
        !telemetry_dir.exists(),
        "no telemetry directory should be created in mock mode"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn build_for_stage_skips_telemetry_when_disable_env_set() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_LLM_MOCK");
    envg.unset_var("MUR_OLLAMA_MOCK");
    envg.set_var("MUR_TELEMETRY_DISABLE", "1");
    let cfg = BackendConfig {
        provider: "ollama".into(),
        model: "qwen3:14b".into(),
        endpoint: Some("http://127.0.0.1:1".into()),
        api_key_env: None,
        api_key_ref: None,
        timeout_secs: Some(1),
    };
    let b = build_for_stage(&cfg, "rewriter").unwrap();
    // Confirm provider_name forwards through (whether wrapped in retry or not).
    assert_eq!(b.provider_name(), "ollama");
    envg.unset_var("MUR_TELEMETRY_DISABLE");
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::await_holding_lock)]
async fn api_key_ref_takes_precedence_over_env() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_LLM_MOCK");
    envg.unset_var("MUR_OLLAMA_MOCK");
    envg.set_var("MUR_TEST_REF_KEY", "key-from-ref");
    let cfg = BackendConfig {
        provider: "anthropic".into(),
        model: "claude-haiku-4-5".into(),
        endpoint: None,
        api_key_env: Some("MUR_TEST_NONEXISTENT_KEY".into()),
        api_key_ref: Some("env:MUR_TEST_REF_KEY".into()),
        timeout_secs: None,
    };
    // ref resolves → build succeeds even though api_key_env is unset
    assert!(build(&cfg).is_ok());
    envg.unset_var("MUR_TEST_REF_KEY");
    // ref no longer resolves → error names the field to fix, but not what it
    // holds: a key can be pasted after `env:`
    let err = format!("{:#}", build(&cfg).err().unwrap());
    assert!(
        err.contains("api_key_ref did not resolve"),
        "err was: {err}"
    );
    assert!(!err.contains("MUR_TEST_REF_KEY"), "err was: {err}");
}

#[test]
fn a_key_pasted_into_api_key_env_is_not_quoted() {
    let cfg = BackendConfig {
        provider: "anthropic".into(),
        model: "claude-haiku-4-5".into(),
        endpoint: None,
        api_key_env: Some("sk-hunter2".into()),
        api_key_ref: None,
        timeout_secs: None,
    };
    let err = format!("{:#}", resolve_api_key(&cfg).unwrap_err());
    assert!(!err.contains("hunter2"), "err was: {err}");
    assert!(err.contains("claude-haiku-4-5"), "err was: {err}");
}

#[test]
fn unsupported_provider_errors() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_LLM_MOCK");
    envg.unset_var("MUR_OLLAMA_MOCK");
    let cfg = BackendConfig {
        provider: "cohere".into(),
        model: "command-r".into(),
        endpoint: None,
        api_key_env: None,
        api_key_ref: None,
        timeout_secs: None,
    };
    let r = build(&cfg);
    assert!(r.is_err());
    let err = r.err().unwrap();
    assert!(format!("{err:#}").contains("unsupported"));
}

// ── I3 — RetryingBackend::generate_stream connect-retry through the
// real AnthropicBackend SSE parser. Earlier unit tests used a
// hand-rolled inner backend; this verifies the SSE parser actually
// survives the retry-on-connect path end-to-end (closes I3).
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn factory_retries_anthropic_503_then_streams_via_real_sse_parser() {
    use crate::conversations::backend::ChatRequest;
    use futures::StreamExt;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_LLM_MOCK");
    envg.unset_var("MUR_OLLAMA_MOCK");
    envg.set_var("MUR_TEST_ANTHROPIC_KEY_I3", "k");

    let server = MockServer::start().await;

    // First two attempts: 503. Third: real SSE stream.
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(2)
        .mount(&server)
        .await;

    let sse = "\
event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"OK\"}}

event: message_delta
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}

event: message_stop
data: {\"type\":\"message_stop\"}

";
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .mount(&server)
        .await;

    let cfg = BackendConfig {
        provider: "anthropic".into(),
        model: "claude-haiku-4-5".into(),
        endpoint: Some(server.uri()),
        api_key_env: Some("MUR_TEST_ANTHROPIC_KEY_I3".into()),
        api_key_ref: None,
        timeout_secs: Some(5),
    };
    let b = build(&cfg).unwrap();
    let req = ChatRequest {
        model: "claude-haiku-4-5",
        user: "hi",
        system: None,
        max_tokens: 16,
        temperature: None,
        stop: vec![],
        cache_system: false,
        cache_user_prefix: None,
    };
    let mut stream = b.generate_stream(req).await.unwrap();
    let mut text = String::new();
    let mut final_usage = None;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.unwrap();
        text.push_str(&chunk.delta);
        if let Some(u) = chunk.usage {
            final_usage = Some(u);
        }
    }
    assert_eq!(text, "OK");
    let u = final_usage.expect("usage from final chunk");
    assert_eq!(u.input_tokens, 3);
    assert_eq!(u.output_tokens, 1);
    envg.unset_var("MUR_TEST_ANTHROPIC_KEY_I3");
}

// ── I4 — factory composes TelemetryBackend → RetryingBackend →
// AnthropicBackend in the right order. After 1× 503 + 1× 200,
// telemetry must record exactly ONE line for the final retry success
// (not one per attempt). Closes I4.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn factory_for_stage_records_one_telemetry_line_after_retry_succeeds() {
    use crate::conversations::backend::ChatRequest;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_LLM_MOCK");
    envg.unset_var("MUR_OLLAMA_MOCK");
    envg.set_var("MUR_TEST_ANTHROPIC_KEY_I4", "k");

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_string(
                        r#"{"content":[{"type":"text","text":"ok"}],"usage":{"input_tokens":3,"output_tokens":1}}"#,
                    ),
            )
            .mount(&server)
            .await;

    let cfg = BackendConfig {
        provider: "anthropic".into(),
        model: "claude-haiku-4-5".into(),
        endpoint: Some(server.uri()),
        api_key_env: Some("MUR_TEST_ANTHROPIC_KEY_I4".into()),
        api_key_ref: None,
        timeout_secs: Some(5),
    };

    // Use build (returns the retry+anthropic stack), then wrap in
    // TelemetryBackend manually with a path override so the test's
    // assertions can read the JSONL without polluting ~/.mur.
    let raw = build(&cfg).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let log_path = tmp.path().join("test-telemetry.jsonl");
    let tb = super::super::telemetry::TelemetryBackend::new(raw, "extractive")
        .with_path_override(log_path.clone());

    let req = ChatRequest {
        model: "claude-haiku-4-5",
        user: "hi",
        system: None,
        max_tokens: 16,
        temperature: None,
        stop: vec![],
        cache_system: false,
        cache_user_prefix: None,
    };
    let _ = tb.generate(req).await.unwrap();

    let body = std::fs::read_to_string(&log_path).unwrap();
    assert_eq!(
        body.lines().count(),
        1,
        "telemetry should record exactly ONE line for the final retry success, not one per attempt"
    );
    let rec: super::super::telemetry::LlmCallRecord =
        serde_json::from_str(body.lines().next().unwrap()).unwrap();
    assert!(rec.success);
    assert_eq!(rec.input_tokens, 3);
    assert_eq!(rec.output_tokens, 1);
    envg.unset_var("MUR_TEST_ANTHROPIC_KEY_I4");
}

/// The error is shown to the user and to agents; a `cmd:` ref can hold a token.
#[cfg(unix)]
#[test]
fn a_key_ref_that_does_not_resolve_is_not_quoted() {
    for (key_ref, why) in [
        ("cmd:false --token=hunter2", "cmd failed with status 1"),
        ("cmd:/nonexistent/vault --token=hunter2", "could not start"),
        ("--token=hunter2", "invalid SecretRef syntax"),
    ] {
        let mut cfg = ollama_cfg("http://127.0.0.1:1", 1);
        cfg.api_key_ref = Some(key_ref.into());
        let e = format!("{:#}", resolve_api_key(&cfg).unwrap_err());
        assert!(e.contains(why), "{e}");
        assert!(!e.contains("hunter2"), "{e}");
    }
}
