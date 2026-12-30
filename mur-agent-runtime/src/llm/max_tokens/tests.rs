use super::*;
use crate::llm::StopReason;
use std::collections::VecDeque;

const CATALOG_JSON: &str = r#"{
  "anthropic": {"models": {
    "big": {"limit": {"context": 1000000, "output": 128000}},
    "small": {"limit": {"context": 200000, "output": 64000}}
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
    seen: Mutex<Vec<Option<u32>>>,
    replies: Mutex<VecDeque<Result<StopReason, &'static str>>>,
}

#[async_trait]
impl LlmClient for Script {
    async fn generate(&self, req: LlmRequest) -> Result<LlmResponse, LlmError> {
        self.seen.lock().unwrap().push(req.max_tokens);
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

/// Send `requests` through the wrapper; return what the provider saw and
/// whether the last call succeeded. `entry.model` must be unique per test:
/// what a model teaches is kept for the whole process.
async fn run(
    entry: ModelEntry,
    replies: Vec<Result<StopReason, &'static str>>,
    requests: &[Option<u32>],
) -> (Vec<Option<u32>>, bool) {
    let script = Arc::new(Script {
        seen: Default::default(),
        replies: Mutex::new(replies.into()),
    });
    let home = tempfile::tempdir().unwrap();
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
