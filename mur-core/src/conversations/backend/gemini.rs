//! Google Generative Language API backend (Gemini). Non-streaming only.
//! Differs from OpenAI in: API key in the `x-goog-api-key` header,
//! system_instruction + contents wire shape, usageMetadata for tokens.
//! See P4 plan task 3.

use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use reqwest::header::HeaderValue;
use serde::{Deserialize, Serialize};

use super::{BackendError, ChatBackend, ChatRequest, ChatResponse, ChatStream, Usage};

pub struct GeminiBackend {
    endpoint: String,
    api_key: String,
    http: reqwest::Client,
}

impl GeminiBackend {
    pub fn new(endpoint: &str, api_key: &str, timeout: Duration) -> Self {
        // A followed redirect would carry the API key with it.
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(mur_agent_runtime::sandbox::reqwest_guard::same_origin_redirect_policy())
            .build()
            .expect("reqwest client build");
        Self {
            endpoint: endpoint.trim_end_matches('/').into(),
            api_key: api_key.trim().into(),
            http,
        }
    }

    /// `error` without this backend's key or the secrets in its endpoint.
    fn mask(&self, error: BackendError) -> BackendError {
        error.masked(&self.endpoint, Some(&self.api_key))
    }

    fn key_header(&self) -> Result<HeaderValue, BackendError> {
        let mut key = HeaderValue::from_str(&self.api_key)
            .map_err(|_| BackendError::MalformedApiKey { provider: "gemini" })?;
        key.set_sensitive(true);
        Ok(key)
    }
}

#[derive(Debug, Serialize)]
struct ApiRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<ApiContent<'a>>,
    contents: Vec<ApiContent<'a>>,
}

#[derive(Debug, Serialize)]
struct ApiContent<'a> {
    parts: Vec<ApiPart<'a>>,
}

#[derive(Debug, Serialize)]
struct ApiPart<'a> {
    text: &'a str,
}

#[derive(Debug, Deserialize)]
struct ApiResponse {
    #[serde(default)]
    candidates: Vec<ApiCandidate>,
    #[serde(default, rename = "usageMetadata")]
    usage_metadata: ApiUsage,
    #[serde(default, rename = "modelVersion")]
    model_version: Option<String>,
}

/// `finishReason` of a reply cut off at the output limit.
const FINISH_MAX_TOKENS: &str = "MAX_TOKENS";

#[derive(Debug, Deserialize)]
struct ApiCandidate {
    content: ApiCandidateContent,
    #[serde(default, rename = "finishReason")]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiCandidateContent {
    #[serde(default)]
    parts: Vec<ApiResponsePart>,
}

#[derive(Debug, Deserialize)]
struct ApiResponsePart {
    #[serde(default)]
    text: String,
}

#[derive(Debug, Default, Deserialize)]
struct ApiUsage {
    #[serde(default, rename = "promptTokenCount")]
    prompt_token_count: u64,
    #[serde(default, rename = "candidatesTokenCount")]
    candidates_token_count: u64,
    /// Subset of `promptTokenCount`, not an additional count — Google bills it
    /// at ~1/10 the input rate, so it has to be split out rather than summed.
    #[serde(default, rename = "cachedContentTokenCount")]
    cached_content_token_count: u64,
}

#[async_trait]
impl ChatBackend for GeminiBackend {
    async fn generate(&self, req: ChatRequest<'_>) -> Result<ChatResponse> {
        let url = format!(
            "{}/v1beta/models/{}:generateContent",
            self.endpoint, req.model
        );

        let body = ApiRequest {
            system_instruction: req.system.map(|s| ApiContent {
                parts: vec![ApiPart { text: s }],
            }),
            contents: vec![ApiContent {
                parts: vec![ApiPart { text: req.user }],
            }],
        };

        let resp = self
            .http
            .post(&url)
            // Not `?key=`: reqwest prints the URL in its errors.
            .header("x-goog-api-key", self.key_header()?)
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|source| {
                self.mask(BackendError::Network {
                    provider: "gemini",
                    source,
                })
            })?;

        let status = resp.status();
        if let Some(e) = BackendError::refused_redirect("gemini", &resp) {
            return Err(self.mask(e).into());
        }
        if !status.is_success() {
            let raw_body = resp.text().await.unwrap_or_default();
            return Err(self.mask(map_error(status, &raw_body, req.model)).into());
        }

        let parsed: ApiResponse = resp.json().await.map_err(|e| BackendError::BadResponse {
            provider: "gemini",
            message: format!("json parse: {e}"),
        })?;

        let text = parsed
            .candidates
            .first()
            .and_then(|c| c.content.parts.first())
            .map(|p| p.text.clone())
            .unwrap_or_default();

        let truncated = parsed
            .candidates
            .first()
            .is_some_and(|c| c.finish_reason.as_deref() == Some(FINISH_MAX_TOKENS));

        let cached = parsed.usage_metadata.cached_content_token_count;
        Ok(ChatResponse {
            served_model: parsed.model_version,
            text,
            truncated,
            usage: Usage {
                // Downstream cost math (and the Anthropic backend it shares a
                // shape with) treats input and cache tokens as disjoint, so the
                // cached slice comes out of the prompt count instead of being
                // charged twice at the full input rate.
                input_tokens: parsed
                    .usage_metadata
                    .prompt_token_count
                    .saturating_sub(cached),
                output_tokens: parsed.usage_metadata.candidates_token_count,
                // Gemini bills cache writes per storage-hour, not per token.
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: cached,
                provider: "gemini",
                model: req.model.into(),
            },
        })
    }

    async fn generate_stream(&self, _req: ChatRequest<'_>) -> Result<ChatStream> {
        anyhow::bail!("GeminiBackend::generate_stream not implemented in P4")
    }

    fn provider_name(&self) -> &'static str {
        "gemini"
    }

    /// `ApiRequest` has no `generationConfig`, so no temperature ever goes
    /// on the wire whatever the caller asked for.
    fn effective_temperature(&self, _model: &str, _requested: Option<f32>) -> Option<f32> {
        None
    }
}

fn map_error(status: reqwest::StatusCode, raw_body: &str, model: &str) -> BackendError {
    use reqwest::StatusCode;
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            // Gemini returns 403 for bad/missing API key (not 401 like Anthropic/OpenAI)
            BackendError::Unauthorized { provider: "gemini" }
        }
        StatusCode::TOO_MANY_REQUESTS => BackendError::RateLimited {
            provider: "gemini",
            retry_after_secs: None,
        },
        StatusCode::NOT_FOUND => BackendError::ModelNotFound {
            provider: "gemini",
            model: model.into(),
        },
        s if s.is_server_error() => BackendError::ServerError {
            provider: "gemini",
            status: s.as_u16(),
        },
        _ => BackendError::BadResponse {
            provider: "gemini",
            message: format!("HTTP {status}: {raw_body}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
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

    /// Provenance callers record `effective_temperature`; it must say
    /// nothing was sent, because `generate` never serializes one.
    #[test]
    fn effective_temperature_is_none_because_none_is_sent() {
        let b = GeminiBackend::new("http://unused", "k", Duration::from_millis(100));
        assert_eq!(b.effective_temperature("gemini-pro-3", Some(0.0)), None);
        assert_eq!(b.effective_temperature("gemini-pro-3", None), None);
        let body = serde_json::to_value(ApiRequest {
            system_instruction: None,
            contents: vec![],
        })
        .unwrap();
        assert!(
            !body.to_string().contains("temperature"),
            "body now carries a temperature; update effective_temperature: {body}"
        );
    }

    #[test]
    fn provider_name_is_gemini() {
        let b = GeminiBackend::new("http://unused", "k", Duration::from_millis(100));
        assert_eq!(b.provider_name(), "gemini");
    }

    #[tokio::test]
    async fn generate_happy_path_with_usage() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-pro-3:generateContent"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_string(r#"{"candidates":[{"content":{"parts":[{"text":"hi"}]}}],"usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":1}}"#),
            )
            .mount(&server)
            .await;

        let b = GeminiBackend::new(&server.uri(), "synthetic-key", Duration::from_secs(5));
        let r = b.generate(req("gemini-pro-3", "hi")).await.unwrap();
        assert_eq!(r.text, "hi");
        assert_eq!(r.usage.input_tokens, 4);
        assert_eq!(r.usage.output_tokens, 1);
        assert_eq!(r.usage.provider, "gemini");
    }

    #[tokio::test]
    async fn a_reply_cut_off_at_the_limit_is_flagged() {
        for (body, truncated) in [
            (
                r#"{"candidates":[{"content":{"parts":[{"text":"h"}]},"finishReason":"MAX_TOKENS"}]}"#,
                true,
            ),
            (
                r#"{"candidates":[{"content":{"parts":[{"text":"h"}]},"finishReason":"STOP"}]}"#,
                false,
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1beta/models/gemini-pro-3:generateContent"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
            let b = GeminiBackend::new(&server.uri(), "synthetic-key", Duration::from_secs(5));
            let r = b.generate(req("gemini-pro-3", "hi")).await.unwrap();
            assert_eq!(r.truncated, truncated, "{body}");
        }
    }

    #[tokio::test]
    async fn cached_prompt_tokens_are_split_out_not_double_counted() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-pro-3:generateContent"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_string(r#"{"candidates":[{"content":{"parts":[{"text":"hi"}]}}],"usageMetadata":{"promptTokenCount":100,"candidatesTokenCount":1,"cachedContentTokenCount":80}}"#),
            )
            .mount(&server)
            .await;

        let b = GeminiBackend::new(&server.uri(), "synthetic-key", Duration::from_secs(5));
        let r = b.generate(req("gemini-pro-3", "hi")).await.unwrap();
        // 100 prompt tokens of which 80 were cached: 20 fresh, 80 at the cache
        // rate. Summing them instead would bill 180 tokens for a 100-token call.
        assert_eq!(r.usage.input_tokens, 20);
        assert_eq!(r.usage.cache_read_input_tokens, 80);
        assert_eq!(r.usage.cache_creation_input_tokens, 0);
    }

    #[tokio::test]
    async fn generate_request_sends_the_api_key_only_as_a_header() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-pro-3:generateContent"))
            .and(header("x-goog-api-key", "synthetic-key"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_string(r#"{"candidates":[{"content":{"parts":[{"text":"ok"}]}}],"usageMetadata":{}}"#),
            )
            .mount(&server)
            .await;

        let b = GeminiBackend::new(&server.uri(), "synthetic-key", Duration::from_secs(5));
        let r = b.generate(req("gemini-pro-3", "hi")).await;
        assert!(
            r.is_ok(),
            "request should succeed when the key matches the header matcher"
        );
        let seen = server.received_requests().await.unwrap();
        assert_eq!(seen[0].url.query(), None);
    }

    /// reqwest names the URL in its errors, and the retry layer logs them.
    #[tokio::test]
    async fn a_network_failure_does_not_show_the_key() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
            .mount(&server)
            .await;
        let b = GeminiBackend::new(&server.uri(), "synthetic-key", Duration::from_millis(200));
        let err = b.generate(req("gemini-test", "hi")).await.unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<BackendError>(),
                Some(BackendError::Network { source, .. }) if source.is_timeout()
            ),
            "got: {err:?}"
        );
        // Debug also covers the source's own fields.
        for shown in [format!("{err:#}"), format!("{err:?}")] {
            assert!(!shown.contains("synthetic-key"), "key leaked: {shown}");
        }
    }

    /// Env vars and the Keychain can hand over a key with a trailing newline,
    /// which a header value cannot carry.
    #[tokio::test]
    async fn whitespace_around_the_key_is_dropped() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("x-goog-api-key", "synthetic-key"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"candidates":[{"content":{"parts":[{"text":"ok"}]}}],"usageMetadata":{}}"#,
            ))
            .mount(&server)
            .await;
        let b = GeminiBackend::new(&server.uri(), " synthetic-key\r\n", Duration::from_secs(5));
        let r = b.generate(req("gemini-test", "hi")).await.unwrap();
        assert_eq!(r.text, "ok");
    }

    #[tokio::test]
    async fn a_key_no_header_can_carry_is_reported_as_a_bad_key() {
        let server = MockServer::start().await;
        let b = GeminiBackend::new(&server.uri(), "synthetic\nkey", Duration::from_secs(5));
        let err = b.generate(req("gemini-test", "hi")).await.unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<BackendError>(),
                Some(BackendError::MalformedApiKey { provider: "gemini" })
            ),
            "got: {err:?}"
        );
        assert!(!format!("{err:?}").contains("synthetic"), "got: {err:?}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn the_key_header_is_marked_sensitive() {
        let b = GeminiBackend::new("http://unused", "synthetic-key", Duration::from_secs(5));
        assert!(b.key_header().unwrap().is_sensitive());
    }

    /// A followed redirect would hand over the key header, along with the
    /// body on a 307.
    #[tokio::test]
    async fn a_redirect_to_another_origin_is_not_followed() {
        let dest = MockServer::start().await;
        let origin = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                // The server echoes the key back, as one that rewrites only the
                // host would.
                ResponseTemplate::new(307).insert_header(
                    "location",
                    format!("{}/moved?key=synthetic-key", dest.uri()).as_str(),
                ),
            )
            .mount(&origin)
            .await;
        let b = GeminiBackend::new(&origin.uri(), "synthetic-key", Duration::from_secs(5));
        let err = b.generate(req("gemini-test", "hi")).await.unwrap_err();
        assert_eq!(origin.received_requests().await.unwrap().len(), 1);
        let seen = dest.received_requests().await.unwrap();
        assert!(seen.is_empty(), "the second origin saw {seen:?}");
        let shown = format!("{err:#}");
        let target = format!("{}/moved", dest.uri());
        assert!(
            matches!(
                err.downcast_ref::<BackendError>(),
                Some(BackendError::Redirected {
                    provider: "gemini",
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
        assert!(!shown.contains("synthetic-key"), "key leaked: {shown}");
    }

    #[tokio::test]
    async fn generate_403_maps_to_unauthorized() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-pro-3:generateContent"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let b = GeminiBackend::new(&server.uri(), "bad-key", Duration::from_secs(5));
        let r = b.generate(req("gemini-pro-3", "hi")).await;
        let err = r.err().unwrap();
        assert!(matches!(
            err.downcast_ref::<BackendError>().unwrap(),
            BackendError::Unauthorized { provider: "gemini" }
        ));
    }

    #[tokio::test]
    async fn generate_429_maps_to_rate_limited() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-pro-3:generateContent"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;
        let b = GeminiBackend::new(&server.uri(), "k", Duration::from_secs(5));
        let r = b.generate(req("gemini-pro-3", "hi")).await;
        assert!(matches!(
            r.err().unwrap().downcast_ref::<BackendError>().unwrap(),
            BackendError::RateLimited { .. }
        ));
    }

    #[tokio::test]
    async fn generate_stream_bails_in_p4() {
        let b = GeminiBackend::new("http://unused", "k", Duration::from_millis(100));
        let r = b.generate_stream(req("gemini-pro-3", "hi")).await;
        assert!(r.is_err());
    }
}
