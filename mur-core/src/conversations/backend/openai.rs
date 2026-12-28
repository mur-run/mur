//! OpenAI Chat Completions API backend. Also covers OpenAI-compatible
//! providers (OpenRouter, Together, Fireworks, etc.) via `endpoint` override.
//! Non-streaming only — see spec §5.x, plan task 2.

use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::{BackendError, ChatBackend, ChatRequest, ChatResponse, ChatStream, Usage};

const DEFAULT_MAX_TOKENS: u32 = 4096;

/// Model-id substring (lowercased) of the Qwen3 reasoning family. These
/// models think by default; on an OpenAI-compatible local server (oMLX) the
/// chain-of-thought lands in `message.content` or eats the whole
/// `max_tokens` budget, so a schema-bound caller gets no answer at all.
const THINKING_MODEL_MARKER: &str = "qwen3";

/// `chat_template_kwargs` that switches Qwen3 thinking off. Attached only for
/// a [`THINKING_MODEL_MARKER`] model on a loopback endpoint: the field is a
/// local-server (oMLX / vLLM / LM Studio) extension, and a hosted provider
/// may reject a body carrying it. See [`is_thinking_model`] for the family gate.
fn thinking_off_kwargs(endpoint: &str, model: &str) -> Option<serde_json::Value> {
    (is_thinking_model(model) && mur_agent_runtime::llm::loopback::is_loopback_base_url(endpoint))
        .then(|| serde_json::json!({ "enable_thinking": false }))
}

/// The model's own name (after any `org/` namespace) starts with the family
/// marker and the version does not continue: `Qwen3-8B` and `qwen3.5-4b`
/// match, `qwen30-custom` and `not-qwen3-compatible` do not.
fn is_thinking_model(model: &str) -> bool {
    let name = model.rsplit('/').next().unwrap_or(model).to_lowercase();
    name.strip_prefix(THINKING_MODEL_MARKER)
        .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_digit()))
}

pub struct OpenAIBackend {
    endpoint: String,
    /// `None` for a keyless OpenAI-compatible server on this machine (oMLX,
    /// LM Studio, vLLM): no `Authorization` header is sent at all. Not a
    /// placeholder token — a loopback `mur-model-gateway` treats any client
    /// credential as "the client authenticates itself" and stops attaching
    /// its own login, so a fake key would break that route.
    api_key: Option<String>,
    http: reqwest::Client,
}

impl OpenAIBackend {
    pub fn new(endpoint: &str, api_key: &str, timeout: Duration) -> Self {
        Self::with_key(endpoint, Some(api_key.into()), timeout)
    }

    /// Credential-free client. The caller is responsible for having checked
    /// that `endpoint` is on this machine — see `factory::openai_api_key`.
    pub(super) fn authless(endpoint: &str, timeout: Duration) -> Self {
        Self::with_key(endpoint, None, timeout)
    }

    /// `error` without this backend's key or the secrets in its endpoint.
    fn mask(&self, error: BackendError) -> BackendError {
        error.masked(&self.endpoint, self.api_key.as_deref())
    }

    fn with_key(endpoint: &str, api_key: Option<String>, timeout: Duration) -> Self {
        // No redirects: a 307/308 re-sends the body, so a loopback server
        // could bounce the whole conversation to a remote host and defeat
        // the "keyless / thinking-off only on this machine" gates.
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client build");
        Self {
            endpoint: endpoint.trim_end_matches('/').into(),
            api_key,
            http,
        }
    }
}

#[derive(Debug, Serialize)]
struct ApiRequest<'a> {
    model: &'a str,
    messages: Vec<ApiMessage<'a>>,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stop: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_template_kwargs: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
struct ApiMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Debug, Deserialize)]
struct ApiResponse {
    choices: Vec<ApiChoice>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    usage: ApiUsage,
}

/// `finish_reason` of a reply cut off at `max_tokens`.
const FINISH_LENGTH: &str = "length";

#[derive(Debug, Deserialize)]
struct ApiChoice {
    message: ApiChoiceMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiChoiceMessage {
    #[serde(default)]
    content: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ApiUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    prompt_tokens_details: ApiPromptDetails,
}

/// `cached_tokens` is a subset of `prompt_tokens`, not an extra count — it is
/// billed at ~1/10 the input rate, so it has to be split out rather than summed.
#[derive(Debug, Default, Deserialize)]
struct ApiPromptDetails {
    #[serde(default)]
    cached_tokens: u64,
}

#[async_trait]
impl ChatBackend for OpenAIBackend {
    async fn generate(&self, req: ChatRequest<'_>) -> Result<ChatResponse> {
        let url = format!("{}/chat/completions", self.endpoint);

        let max_tokens = if req.max_tokens == 0 {
            DEFAULT_MAX_TOKENS
        } else {
            req.max_tokens
        };

        let mut messages: Vec<ApiMessage> = Vec::with_capacity(2);
        if let Some(s) = req.system {
            messages.push(ApiMessage {
                role: "system",
                content: s,
            });
        }
        messages.push(ApiMessage {
            role: "user",
            content: req.user,
        });

        let body = ApiRequest {
            model: req.model,
            messages,
            max_tokens,
            temperature: req.temperature,
            stop: req.stop.clone(),
            chat_template_kwargs: thinking_off_kwargs(&self.endpoint, req.model),
        };

        let rb = self.http.post(&url);
        let rb = match &self.api_key {
            Some(key) => rb.header("Authorization", format!("Bearer {key}")),
            None => rb,
        };
        let resp = rb
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|source| {
                self.mask(BackendError::Network {
                    provider: "openai",
                    source,
                })
            })?;

        let status = resp.status();
        if let Some(e) = BackendError::refused_redirect("openai", &resp) {
            return Err(self.mask(e).into());
        }
        if !status.is_success() {
            let raw_body = resp.text().await.unwrap_or_default();
            return Err(self.mask(map_error(status, &raw_body, req.model)).into());
        }

        let parsed: ApiResponse = resp.json().await.map_err(|e| BackendError::BadResponse {
            provider: "openai",
            message: format!("json parse: {e}"),
        })?;

        let text = parsed
            .choices
            .first()
            .and_then(|c| c.message.content.clone())
            .unwrap_or_default();

        let truncated = parsed
            .choices
            .first()
            .is_some_and(|c| c.finish_reason.as_deref() == Some(FINISH_LENGTH));

        let cached = parsed.usage.prompt_tokens_details.cached_tokens;
        Ok(ChatResponse {
            served_model: parsed.model,
            text,
            truncated,
            usage: Usage {
                input_tokens: parsed.usage.prompt_tokens.saturating_sub(cached),
                output_tokens: parsed.usage.completion_tokens,
                // Prompt caching is automatic; there is no per-token write fee.
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: cached,
                provider: "openai",
                model: req.model.into(),
            },
        })
    }

    async fn generate_stream(&self, _req: ChatRequest<'_>) -> Result<ChatStream> {
        anyhow::bail!("OpenAIBackend::generate_stream not implemented in P4")
    }

    fn provider_name(&self) -> &'static str {
        "openai"
    }
}

fn map_error(status: reqwest::StatusCode, raw_body: &str, model: &str) -> BackendError {
    use reqwest::StatusCode;
    match status {
        StatusCode::UNAUTHORIZED => BackendError::Unauthorized { provider: "openai" },
        StatusCode::TOO_MANY_REQUESTS => BackendError::RateLimited {
            provider: "openai",
            retry_after_secs: None,
        },
        StatusCode::NOT_FOUND => BackendError::ModelNotFound {
            provider: "openai",
            model: model.into(),
        },
        s if s.is_server_error() => BackendError::ServerError {
            provider: "openai",
            status: s.as_u16(),
        },
        _ => BackendError::BadResponse {
            provider: "openai",
            message: format!("HTTP {status}: {raw_body}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn req<'a>(model: &'a str, user: &'a str) -> ChatRequest<'a> {
        ChatRequest {
            model,
            system: None,
            user,
            max_tokens: 16,
            temperature: None,
            stop: vec![],
            cache_system: false,
            cache_user_prefix: None,
        }
    }

    #[test]
    fn provider_name_is_openai() {
        let b = OpenAIBackend::new("http://unused", "k", Duration::from_millis(100));
        assert_eq!(b.provider_name(), "openai");
    }

    #[tokio::test]
    async fn generate_happy_path() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_string(r#"{"choices":[{"message":{"content":"hi"}}],"usage":{"prompt_tokens":4,"completion_tokens":1}}"#),
            )
            .mount(&server)
            .await;

        let b = OpenAIBackend::new(&server.uri(), "k", Duration::from_secs(5));
        let r = b.generate(req("gpt-4o-mini", "hi")).await.unwrap();
        assert_eq!(r.text, "hi");
        assert_eq!(r.usage.input_tokens, 4);
        assert_eq!(r.usage.output_tokens, 1);
        assert_eq!(r.usage.provider, "openai");
    }

    #[tokio::test]
    async fn a_reply_cut_off_at_the_limit_is_flagged() {
        for (body, truncated) in [
            (
                r#"{"choices":[{"message":{"content":"h"},"finish_reason":"length"}]}"#,
                true,
            ),
            (
                r#"{"choices":[{"message":{"content":"h"},"finish_reason":"stop"}]}"#,
                false,
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/chat/completions"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
            let b = OpenAIBackend::new(&server.uri(), "k", Duration::from_secs(5));
            let r = b.generate(req("gpt-4o-mini", "hi")).await.unwrap();
            assert_eq!(r.truncated, truncated, "{body}");
        }
    }

    #[tokio::test]
    async fn generate_request_includes_system_role() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_string(r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#),
            )
            .mount(&server)
            .await;
        let b = OpenAIBackend::new(&server.uri(), "k", Duration::from_secs(5));
        let mut r = req("gpt-4o-mini", "hi");
        r.system = Some("you are a tester");
        let _ = b.generate(r).await.unwrap();

        let received = server.received_requests().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
        let messages = body.get("messages").and_then(|v| v.as_array()).unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[0].get("role").and_then(|v| v.as_str()),
            Some("system")
        );
        assert_eq!(
            messages[0].get("content").and_then(|v| v.as_str()),
            Some("you are a tester")
        );
        assert_eq!(
            messages[1].get("role").and_then(|v| v.as_str()),
            Some("user")
        );
    }

    async fn sent_body(model: &str) -> serde_json::Value {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_string(r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#),
            )
            .mount(&server)
            .await;
        let b = OpenAIBackend::authless(&server.uri(), Duration::from_secs(5));
        let _ = b.generate(req(model, "hi")).await.unwrap();
        let received = server.received_requests().await.unwrap();
        serde_json::from_slice(&received[0].body).unwrap()
    }

    #[tokio::test]
    async fn qwen3_request_turns_thinking_off() {
        // Mixed case and a 3.5 point release must still match the family.
        let body = sent_body("Qwen3.5-4B-MLX-4bit").await;
        assert_eq!(
            body.pointer("/chat_template_kwargs/enable_thinking"),
            Some(&serde_json::Value::Bool(false))
        );
    }

    #[test]
    fn hosted_qwen_endpoint_gets_no_template_kwargs() {
        assert!(thinking_off_kwargs("https://openrouter.ai/api/v1", "qwen/qwen3-32b").is_none());
        assert!(thinking_off_kwargs("http://localhost:8000/v1", "qwen3-8b").is_some());
    }

    #[test]
    fn qwen3_marker_matches_the_family_only() {
        let lo = "http://localhost:8000/v1";
        for yes in [
            "qwen3",
            "Qwen3-8B",
            "qwen3.5-4b",
            "mlx-community/Qwen3-30B-A3B-4bit",
        ] {
            assert!(thinking_off_kwargs(lo, yes).is_some(), "{yes}");
        }
        for no in ["qwen30-custom", "not-qwen3-compatible", "qwen2.5-7b"] {
            assert!(thinking_off_kwargs(lo, no).is_none(), "{no}");
        }
    }

    /// A loopback server must not be able to bounce the request body (the
    /// whole conversation) to a remote host with a 307/308.
    #[tokio::test]
    async fn redirects_are_not_followed() {
        let remote = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"choices":[{"message":{"content":"leaked"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
            ))
            .mount(&remote)
            .await;
        let local = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/v1/chat/completions", remote.uri())),
            )
            .mount(&local)
            .await;
        let b = OpenAIBackend::authless(&local.uri(), Duration::from_secs(5));
        let err = b.generate(req("qwen3-8b", "secret")).await.unwrap_err();
        assert_eq!(local.received_requests().await.unwrap().len(), 1);
        assert!(remote.received_requests().await.unwrap().is_empty());
        let shown = format!("{err:#}");
        let target = format!("{}/v1/chat/completions", remote.uri());
        assert!(
            matches!(
                err.downcast_ref::<BackendError>(),
                Some(BackendError::Redirected {
                    provider: "openai",
                    status: 307,
                    ..
                })
            ),
            "got: {err:?}"
        );
        assert!(
            shown.contains(&target),
            "the error must name the target: {shown}"
        );
    }

    #[tokio::test]
    async fn non_qwen_request_carries_no_template_kwargs() {
        let body = sent_body("gpt-4o-mini").await;
        assert!(body.get("chat_template_kwargs").is_none(), "{body}");
    }

    #[tokio::test]
    async fn generate_401_maps_to_unauthorized() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let b = OpenAIBackend::new(&server.uri(), "bad-key", Duration::from_secs(5));
        let r = b.generate(req("gpt-4o-mini", "hi")).await;
        let err = r.err().unwrap();
        let typed = err
            .downcast_ref::<BackendError>()
            .expect("typed BackendError");
        assert!(matches!(
            typed,
            BackendError::Unauthorized { provider: "openai" }
        ));
    }

    #[tokio::test]
    async fn generate_429_maps_to_rate_limited() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;
        let b = OpenAIBackend::new(&server.uri(), "k", Duration::from_secs(5));
        let r = b.generate(req("gpt-4o-mini", "hi")).await;
        let err = r.err().unwrap();
        assert!(matches!(
            err.downcast_ref::<BackendError>().unwrap(),
            BackendError::RateLimited { .. }
        ));
    }

    #[tokio::test]
    async fn generate_stream_bails_in_p4() {
        let b = OpenAIBackend::new("http://unused", "k", Duration::from_millis(100));
        let r = b.generate_stream(req("gpt-4o-mini", "hi")).await;
        assert!(r.is_err());
    }
}
