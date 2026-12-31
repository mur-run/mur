use super::*;
use crate::llm::StopReason;
use std::collections::VecDeque;

const CATALOG_JSON: &str = r#"{
  "anthropic": {"models": {
    "big": {"limit": {"context": 1000000, "output": 128000}},
    "small": {"limit": {"context": 200000, "output": 64000}},
    "tiny": {"limit": {"context": 200000, "output": 8192}}
  }},
  "openai": {"models": {"gpt": {"limit": {"context": 1050000, "output": 128000}}}},
  "deepseek": {"models": {"ds": {"limit": {"context": 1048576, "output": 393216}}}}
}"#;

fn entry(provider: &str, model: &str) -> ModelEntry {
    ModelEntry {
        provider: provider.into(),
        model: model.into(),
        ..Default::default()
    }
}

fn tokens(entry: &ModelEntry, learned: Learned) -> Option<u32> {
    let catalog = mur_model_catalog::parse_catalog(CATALOG_JSON).unwrap();
    resolve(entry, Some(&catalog), learned).map(|c| c.tokens)
}

#[test]
fn each_model_gets_its_own_maximum() {
    let none = Learned::default();
    assert_eq!(tokens(&entry("claude", "big"), none), Some(128_000));
    assert_eq!(tokens(&entry("anthropic", "small"), none), Some(64_000));
    // DeepSeek stops at 64K by itself; its maximum is above the automatic one.
    let deepseek = ModelEntry {
        vendor: Some("deepseek".into()),
        ..entry("openai", "ds")
    };
    assert_eq!(tokens(&deepseek, none), Some(AUTO_CEILING));
    // Refused without a named maximum: drop the value where the API allows it.
    let refused = Learned {
        refused: true,
        ..none
    };
    assert_eq!(tokens(&deepseek, refused), None);
    assert_eq!(
        tokens(&entry("claude", "big"), refused),
        Some(GUESSED_CEILING)
    );
    // Left on the provider's own default, so nothing is sent.
    assert_eq!(tokens(&entry("codex", "gpt"), none), None);
    assert_eq!(tokens(&entry("ollama", "local"), none), None);
}

#[test]
fn models_yaml_wins_and_zero_counts_as_unset() {
    let configured = |n| ModelEntry {
        max_tokens: Some(n),
        ..entry("claude", "big")
    };
    let none = Learned::default();
    assert_eq!(tokens(&configured(9_000), none), Some(9_000));
    assert_eq!(tokens(&configured(300_000), none), Some(300_000));
    assert_eq!(tokens(&configured(0), none), Some(128_000));
}

#[test]
fn an_unlisted_model_starts_low_and_is_raised() {
    let unlisted = entry("claude", "unlisted");
    let raise = Learned {
        raise: true,
        ..Default::default()
    };
    assert_eq!(tokens(&unlisted, Learned::default()), Some(GUESSED_CEILING));
    assert_eq!(tokens(&unlisted, raise), Some(AUTO_CEILING));
    let refused = Learned {
        refused: true,
        ..raise
    };
    assert_eq!(tokens(&unlisted, refused), Some(GUESSED_CEILING));
    let named = Learned {
        max: Some(64_000),
        ..raise
    };
    assert_eq!(tokens(&unlisted, named), Some(64_000));
    // DeepSeek takes a request without a value, so there is nothing to guess.
    let deepseek = ModelEntry {
        vendor: Some("deepseek".into()),
        ..entry("openai", "unlisted")
    };
    assert_eq!(tokens(&deepseek, Learned::default()), None);
}

#[test]
fn the_ceiling_leaves_room_for_the_prompt() {
    let req = |bytes: usize| LlmRequest {
        messages: vec![RichMessage::Text {
            role: "user".into(),
            content: "x".repeat(bytes),
        }],
        ..Default::default()
    };
    let ceiling = |source| Ceiling {
        tokens: 64_000,
        source,
        context: Some(200_000),
    };
    let automatic = ceiling(Source::Catalog);
    assert_eq!(automatic.fit(&req(3_000)), 64_000);
    assert_eq!(automatic.fit(&req(450_000)), 50_000);
    assert_eq!(automatic.fit(&req(900_000)), GUESSED_CEILING);
    assert_eq!(ceiling(Source::Configured).fit(&req(900_000)), 64_000);
}

#[test]
fn reads_the_maximum_a_refusal_names() {
    let body = r#"{"error":{"message":"max_tokens: 128001 > 128000, which is the maximum"}}"#;
    assert_eq!(named_maximum(body), Some(128_000));
    assert_eq!(named_maximum("max_tokens must be positive"), None);
}

/// Answers from a script and records the ceiling each call arrived with.
struct Script {
    first_pair: Option<tokio::sync::Barrier>,
    seen: Mutex<Vec<Option<u32>>>,
    replies: Mutex<VecDeque<Result<StopReason, &'static str>>>,
}

#[async_trait]
impl LlmClient for Script {
    async fn generate(&self, req: LlmRequest) -> Result<LlmResponse, LlmError> {
        let attempt = {
            let mut seen = self.seen.lock().unwrap();
            seen.push(req.max_tokens);
            seen.len()
        };
        if let Some(barrier) = &self.first_pair
            && attempt <= 2
        {
            barrier.wait().await;
        }
        let next = self.replies.lock().unwrap().pop_front();
        match next.unwrap_or(Ok(StopReason::EndTurn)) {
            Err(body) => Err(LlmError::Rejected(400, body.into())),
            Ok(stop_reason) => Ok(LlmResponse {
                text: "text".into(),
                input_tokens: 0,
                output_tokens: 0,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                model: "script".into(),
                tool_calls: vec![],
                stop_reason,
                registry_key: None,
            }),
        }
    }

    fn model_name(&self) -> &str {
        "script"
    }
}

fn home_with_catalog() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    let path = mur_model_catalog::cache_path(home.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, CATALOG_JSON).unwrap();
    home
}

/// `model` at an address only `test` uses. What a model teaches is kept for
/// the whole process, per address.
fn entry_for(test: &str, provider: &str, model: &str) -> ModelEntry {
    ModelEntry {
        base_url: Some(format!("http://{test}.invalid")),
        ..entry(provider, model)
    }
}

/// Send `requests` through the wrapper; return what the provider saw and
/// whether the last call succeeded. `entry` must be unique per test, see
/// [`entry_for`].
async fn run(
    entry: ModelEntry,
    replies: Vec<Result<StopReason, &'static str>>,
    requests: &[Option<u32>],
) -> (Vec<Option<u32>>, bool) {
    let script = Arc::new(Script {
        first_pair: None,
        seen: Default::default(),
        replies: Mutex::new(replies.into()),
    });
    let home = home_with_catalog();
    let client = with_output_ceiling(script.clone(), &entry, home.path());
    let mut ok = true;
    for max_tokens in requests {
        let req = LlmRequest {
            max_tokens: *max_tokens,
            ..Default::default()
        };
        ok = client.generate(req).await.is_ok();
    }
    let seen = script.seen.lock().unwrap().clone();
    (seen, ok)
}

const TOO_HIGH: &str = "max_tokens: 90000 > 8192, which is the maximum allowed";

#[tokio::test]
async fn a_refused_ceiling_is_replaced_by_the_named_maximum() {
    let e = ModelEntry {
        max_tokens: Some(90_000),
        ..entry("claude", "refuses-named")
    };
    let (seen, ok) = run(e, vec![Err(TOO_HIGH)], &[None, None]).await;
    assert_eq!(seen, [Some(90_000), Some(8_192), Some(8_192)]);
    assert!(ok);
}

#[tokio::test]
async fn concurrent_refusals_keep_the_smaller_maximum() {
    const LOW: &str = "max_tokens: 64000 > 8192, which is the maximum allowed";
    const HIGH: &str = "max_tokens: 64000 > 16384, which is the maximum allowed";
    for (name, first, second, first_retry) in [
        ("high-first", HIGH, LOW, 16_384),
        ("low-first", LOW, HIGH, 8_192),
    ] {
        let e = entry_for(name, "claude", "small");
        let home = home_with_catalog();
        // Both requests are in flight before the script gives either answer.
        // With join! each refusal runs through to its retry before the next.
        let script = Arc::new(Script {
            first_pair: Some(tokio::sync::Barrier::new(2)),
            seen: Default::default(),
            replies: Mutex::new([Err(first), Ok(StopReason::EndTurn), Err(second)].into()),
        });
        let client = with_output_ceiling(script.clone(), &e, home.path());
        let (a, b) = tokio::join!(
            client.generate(LlmRequest::default()),
            client.generate(LlmRequest::default())
        );
        assert!(a.is_ok() && b.is_ok(), "{a:?} {b:?}");
        assert_eq!(
            *script.seen.lock().unwrap(),
            [Some(64_000), Some(64_000), Some(first_retry), Some(8_192)],
            "{name}"
        );
        assert_eq!(learned(&e).max, Some(8_192));
    }
}

#[tokio::test]
async fn the_last_refusal_teaches_the_next_call_without_another_retry() {
    let e = entry_for("last-refusal", "claude", "big");
    let replies = vec![
        Err("max_tokens: 128000 > 64000, which is the maximum allowed"),
        Err("max_tokens: 64000 > 32768, which is the maximum allowed"),
        Err("max_tokens: 32768 > 8192, which is the maximum allowed"),
    ];
    let (seen, ok) = run(e.clone(), replies, &[None]).await;
    assert!(!ok);
    assert_eq!(seen, [Some(128_000), Some(64_000), Some(32_768)]);

    let (seen, ok) = run(e, vec![], &[None]).await;
    assert!(ok);
    assert_eq!(seen, [Some(8_192)]);
}

#[tokio::test]
async fn hitting_the_guess_raises_the_next_call() {
    let e = entry("claude", "hits-the-guess");
    let (seen, _) = run(e, vec![Ok(StopReason::MaxTokens)], &[None, None]).await;
    assert_eq!(seen, [Some(GUESSED_CEILING), Some(AUTO_CEILING)]);
}

#[tokio::test]
async fn a_request_with_its_own_value_is_left_alone() {
    let e = entry("claude", "explicit-value");
    let replies = vec![Ok(StopReason::MaxTokens), Err(TOO_HIGH)];
    let (seen, ok) = run(e.clone(), replies, &[Some(16), Some(400)]).await;
    assert_eq!(seen, [Some(16), Some(400)]);
    assert!(!ok, "the caller's own value is not retried");
    let state = learned(&e);
    assert!(!state.raise && state.max.is_none() && !state.refused);
}

#[tokio::test]
async fn an_unrelated_refusal_is_not_retried() {
    let e = entry("claude", "refuses-other");
    let (seen, ok) = run(e, vec![Err("image too large")], &[None]).await;
    assert_eq!(seen, [Some(GUESSED_CEILING)]);
    assert!(!ok);
}

const UNEXPLAINED: &str = r#"{"error":{"message":"max_tokens is not accepted"}}"#;

/// As Anthropic sends it: prompt and ceiling together exceed the window.
const OVER_WINDOW: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"input length and `max_tokens` exceed context limit: 150000 + 64000 > 200000, decrease input length or `max_tokens` and try again"}}"#;

/// The same or a larger ceiling would only be refused again.
#[tokio::test]
async fn a_retry_asks_for_less_or_not_at_all() {
    let deepseek = ModelEntry {
        vendor: Some("deepseek".into()),
        ..entry_for("less", "openai", "ds")
    };
    let guess = Some(GUESSED_CEILING);
    for (entry, seen_by_provider) in [
        // Nothing smaller to try: one request per call, and no change.
        (entry_for("less", "claude", "tiny"), vec![Some(8_192); 2]),
        (entry_for("less", "claude", "unlisted"), vec![guess; 2]),
        // Something smaller: tried at once, and kept.
        (
            entry_for("less", "claude", "small"),
            vec![Some(64_000), guess, guess],
        ),
        (deepseek, vec![Some(AUTO_CEILING), None, None]),
    ] {
        let model = entry.model.clone();
        let (seen, _) = run(entry, vec![Err(UNEXPLAINED)], &[None, None]).await;
        assert_eq!(seen, seen_by_provider, "{model}");
    }
}

/// Only this prompt was too long, so the next request asks for the full
/// ceiling again.
#[tokio::test]
async fn a_long_prompt_lowers_the_ceiling_once() {
    let e = entry_for("long-prompt", "claude", "small");
    let (seen, ok) = run(e, vec![Err(OVER_WINDOW)], &[None, None]).await;
    assert_eq!(seen, [Some(64_000), Some(GUESSED_CEILING), Some(64_000)]);
    assert!(ok);
}

/// Refuses every ceiling above the guess, two requests at a time.
struct RefusesPairs(tokio::sync::Barrier);

#[async_trait]
impl LlmClient for RefusesPairs {
    async fn generate(&self, req: LlmRequest) -> Result<LlmResponse, LlmError> {
        if req.max_tokens > Some(GUESSED_CEILING) {
            self.0.wait().await;
            return Err(LlmError::Rejected(400, UNEXPLAINED.into()));
        }
        crate::llm::stub::StubLlm::with_default_scenarios()
            .generate(req)
            .await
    }

    fn model_name(&self) -> &str {
        "refuses-pairs"
    }
}

/// The first call to learn from a refusal must not leave the other without
/// its retry.
#[tokio::test]
async fn calls_refused_together_are_both_retried() {
    let e = entry_for("together", "claude", "small");
    let home = home_with_catalog();
    let refuses = Arc::new(RefusesPairs(tokio::sync::Barrier::new(2)));
    let client = with_output_ceiling(refuses, &e, home.path());
    let (a, b) = tokio::join!(
        client.generate(LlmRequest::default()),
        client.generate(LlmRequest::default())
    );
    assert!(a.is_ok() && b.is_ok(), "{a:?} {b:?}");
}

/// Through the real client. A larger ceiling cannot help when it was the
/// window that ran out.
#[tokio::test]
async fn a_full_context_window_does_not_raise_the_guess() {
    let _serial = crate::llm::MOCK_SERVER_LOCK.lock().await;
    let server = httpmock::MockServer::start_async().await;
    let asked_for_the_guess = server
        .mock_async(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/v1/messages")
                .json_body_partial(format!(r#"{{"max_tokens": {GUESSED_CEILING}}}"#));
            then.status(200).json_body(serde_json::json!({
                "content": [{"type": "text", "text": "half"}],
                "stop_reason": "model_context_window_exceeded",
                "usage": {"input_tokens": 190_000, "output_tokens": 2_000}
            }));
        })
        .await;
    let e = ModelEntry {
        base_url: Some(server.base_url()),
        ..entry("claude", "fills-the-window")
    };
    let inner = crate::llm::anthropic::AnthropicClient::new(
        server.base_url(),
        "test-key".into(),
        e.model.clone(),
    );
    let home = home_with_catalog();
    let client = with_output_ceiling(Arc::new(inner), &e, home.path());
    for _ in 0..2 {
        let _ = client.generate(LlmRequest::default()).await;
    }
    asked_for_the_guess.assert_hits_async(2).await;
}
