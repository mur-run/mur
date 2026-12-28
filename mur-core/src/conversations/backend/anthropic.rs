//! Anthropic Claude API backend. Raw HTTP via reqwest — no Rust SDK
//! exists for Anthropic. Non-streaming only in P1; streaming lands in P2.
//!
//! See spec §5.2.

use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use serde::Deserialize;

use super::{
    BackendError, CUT_OFF, ChatBackend, ChatChunk, ChatRequest, ChatResponse, ChatStream, Usage,
};
use crate::conversations::utf8_chunks::utf8_chunks;
use crate::model_discovery::ANTHROPIC_VERSION;

const DEFAULT_MAX_TOKENS: u32 = 4096;

pub struct AnthropicBackend {
    endpoint: String,
    /// `None` for `provider: claude`: the loopback gateway attaches the
    /// Claude Code login itself, so no credential header is sent.
    api_key: Option<String>,
    http: reqwest::Client,
}

impl AnthropicBackend {
    /// Construct from explicit api_key + endpoint. Pulls api_key from
    /// the env var named in BackendConfig.api_key_env at the factory
    /// boundary; this constructor takes the resolved key.
    pub fn new(endpoint: &str, api_key: &str, timeout: Duration) -> Self {
        Self::with_key(endpoint, Some(api_key.into()), timeout)
    }

    /// Credential-free client for the loopback `mur-model-gateway`
    /// (`provider: claude`). The caller is responsible for having
    /// validated `endpoint` as loopback — see `factory::build_raw`.
    pub fn authless(endpoint: &str, timeout: Duration) -> Self {
        Self::with_key(endpoint, None, timeout)
    }

    /// `error` without this backend's key or the secrets in its endpoint.
    fn mask(&self, error: BackendError) -> BackendError {
        error.masked(&self.endpoint, self.api_key.as_deref())
    }

    fn with_key(endpoint: &str, api_key: Option<String>, timeout: Duration) -> Self {
        // No redirects: reqwest forwards `x-api-key` to another host, and a
        // 307/308 re-sends the conversation with it (#3096).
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

// ── Wire types ──────────────────────────────────────────────────────────────

/// `stop_reason` of a reply cut off at `max_tokens`.
const STOP_MAX_TOKENS: &str = "max_tokens";

#[derive(Debug, Deserialize)]
struct ApiResponse {
    content: Vec<ApiContentBlock>,
    #[serde(default)]
    model: Option<String>,
    usage: ApiUsage,
    #[serde(default)]
    stop_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiContentBlock {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: String,
}

#[derive(Debug, Deserialize)]
struct ApiUsage {
    input_tokens: u64,
    output_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
}

#[derive(Debug, Default, Deserialize)]
struct ApiError {
    #[serde(default)]
    error: ApiErrorBody,
}

#[derive(Debug, Default, Deserialize)]
struct ApiErrorBody {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    message: String,
}

/// The `temperature` to send for `model`, dropping it on models that reject
/// sampling parameters with a 400.
///
/// Sampling params (`temperature` / `top_p` / `top_k`) were removed from Opus
/// 4.7 onward and from the Fable/Sonnet-5 line. The previous check was
/// `starts_with("claude-opus-4-7")` — a single hardcoded model, which went
/// stale the moment a newer model became the default and would have started
/// 400ing every request that carries a temperature. Keeping the list in one
/// named place makes the next model addition a one-line edit in an obvious
/// spot rather than a silent outage.
fn sampling_temperature(model: &str, requested: Option<f32>) -> Option<f32> {
    const REJECTS_SAMPLING: &[&str] = &[
        "claude-opus-5",
        "claude-opus-4-8",
        "claude-opus-4-7",
        "claude-sonnet-5",
        "claude-fable-5",
        "claude-mythos-5",
        "claude-haiku-5",
    ];
    if REJECTS_SAMPLING.iter().any(|m| model.starts_with(m)) {
        if requested.is_some() {
            tracing::debug!(
                model,
                "dropping temperature — sampling params 400 on this model"
            );
        }
        return None;
    }
    requested
}

impl AnthropicBackend {
    /// POST builder shared by `generate` and `generate_stream`: the API key
    /// header is attached only when this client holds one.
    fn request(&self, url: &str) -> reqwest::RequestBuilder {
        let rb = self.http.post(url);
        let rb = match &self.api_key {
            Some(key) => rb.header("x-api-key", key),
            None => rb,
        };
        rb.header("anthropic-version", ANTHROPIC_VERSION)
    }
}

// ── Trait impl ──────────────────────────────────────────────────────────────

#[async_trait]
impl ChatBackend for AnthropicBackend {
    async fn generate(&self, req: ChatRequest<'_>) -> Result<ChatResponse> {
        let url = format!("{}/v1/messages", self.endpoint);

        let temperature = sampling_temperature(req.model, req.temperature);

        let body = build_request_body(&req, temperature, false /* stream */);

        let resp = self
            .request(&url)
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|source| {
                self.mask(BackendError::Network {
                    provider: "anthropic",
                    source,
                })
            })?;

        let status = resp.status();
        if let Some(e) = BackendError::refused_redirect("anthropic", &resp) {
            return Err(self.mask(e).into());
        }
        if !status.is_success() {
            let raw_body = resp.text().await.unwrap_or_default();
            return Err(self.mask(map_error(status, &raw_body, req.model)).into());
        }

        let parsed: ApiResponse = resp.json().await.map_err(|e| BackendError::BadResponse {
            provider: "anthropic",
            message: format!("json parse: {e}"),
        })?;

        // Concatenate all text blocks; ignore non-text variants.
        let text = parsed
            .content
            .iter()
            .filter(|b| b.kind == "text")
            .map(|b| b.text.as_str())
            .collect::<String>();

        Ok(ChatResponse {
            served_model: parsed.model,
            text,
            truncated: parsed.stop_reason.as_deref() == Some(STOP_MAX_TOKENS),
            usage: Usage {
                input_tokens: parsed.usage.input_tokens,
                output_tokens: parsed.usage.output_tokens,
                cache_creation_input_tokens: parsed.usage.cache_creation_input_tokens,
                cache_read_input_tokens: parsed.usage.cache_read_input_tokens,
                provider: "anthropic",
                model: req.model.into(),
            },
        })
    }

    async fn generate_stream(&self, req: ChatRequest<'_>) -> Result<ChatStream> {
        use futures::stream::StreamExt;
        let url = format!("{}/v1/messages", self.endpoint);

        let temperature = sampling_temperature(req.model, req.temperature);
        let body = build_request_body(&req, temperature, true /* stream */);

        let resp = self
            .request(&url)
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|source| {
                self.mask(BackendError::Network {
                    provider: "anthropic",
                    source,
                })
            })?;

        let status = resp.status();
        if let Some(e) = BackendError::refused_redirect("anthropic", &resp) {
            return Err(self.mask(e).into());
        }
        if !status.is_success() {
            let raw_body = resp.text().await.unwrap_or_default();
            return Err(self.mask(map_error(status, &raw_body, req.model)).into());
        }

        let model = req.model.to_string();
        // Fused: the loop polls again after the end to read the last block.
        let text_stream = utf8_chunks(resp.bytes_stream()).fuse();
        let chunk_stream = futures::stream::unfold(
            (
                text_stream,
                String::new(),
                ChatChunk::default(),
                false,
                model,
            ),
            move |(mut inner, mut buf, mut last, done, model)| async move {
                if done {
                    return None;
                }
                loop {
                    if let Some(end) = buf.find("\n\n") {
                        let block: String = buf.drain(..=end + 1).collect();
                        match parse_sse_block(&block, &model) {
                            SseEvent::TextDelta(text) => {
                                return Some((
                                    Ok(ChatChunk {
                                        delta: text,
                                        ..Default::default()
                                    }),
                                    (inner, buf, last, false, model),
                                ));
                            }
                            SseEvent::Ending { usage, truncated } => {
                                last.usage = usage.or(last.usage);
                                last.truncated |= truncated;
                                continue;
                            }
                            SseEvent::Stop => {
                                return Some((
                                    Ok(last),
                                    (inner, buf, ChatChunk::default(), true, model),
                                ));
                            }
                            SseEvent::Ignore => continue,
                            SseEvent::Failed(message) => {
                                return Some((
                                    Err(stream_failed(message)),
                                    (inner, buf, ChatChunk::default(), true, model),
                                ));
                            }
                            SseEvent::Error(e) => {
                                return Some((
                                    Err(e),
                                    (inner, buf, ChatChunk::default(), true, model),
                                ));
                            }
                        }
                    }
                    match inner.next().await {
                        Some(Ok(text)) => match text {
                            Ok(s) => {
                                buf.push_str(&s);
                                // On the whole buffer: the `\r` may have come in the
                                // chunk before.
                                if buf.contains("\r\n") {
                                    buf = buf.replace("\r\n", "\n");
                                }
                            }
                            Err(e) => {
                                return Some((
                                    Err(BackendError::BadResponse {
                                        provider: "anthropic",
                                        message: format!("non-utf8 in SSE stream: {e}"),
                                    }
                                    .into()),
                                    (inner, buf, ChatChunk::default(), true, model),
                                ));
                            }
                        },
                        Some(Err(e)) => {
                            return Some((
                                Err(BackendError::Network {
                                    provider: "anthropic",
                                    source: e,
                                }
                                .into()),
                                (inner, buf, ChatChunk::default(), true, model),
                            ));
                        }
                        None => {
                            // EOF without `message_stop`. The last block may lack only
                            // its blank line: end it and read it like any other. One
                            // that was cut off part-way cannot be read, so drop it.
                            let rest = std::mem::take(&mut buf);
                            if !rest.trim().is_empty()
                                && !matches!(parse_sse_block(&rest, &model), SseEvent::Error(_))
                            {
                                buf = rest + "\n\n";
                                continue;
                            }
                            // The usage follows the last of the text, so with it the
                            // answer is complete and without it the answer is not.
                            let end = if last.usage.is_some() {
                                Ok(last)
                            } else {
                                Err(stream_failed(CUT_OFF.into()))
                            };
                            return Some((end, (inner, buf, ChatChunk::default(), true, model)));
                        }
                    }
                }
            },
        );
        let (endpoint, api_key) = (self.endpoint.clone(), self.api_key.clone());
        Ok(Box::pin(chunk_stream.map(move |chunk| {
            chunk.map_err(|e| match e.downcast::<BackendError>() {
                Ok(e) => e.masked(&endpoint, api_key.as_deref()).into(),
                Err(e) => e,
            })
        })))
    }

    fn provider_name(&self) -> &'static str {
        "anthropic"
    }

    fn effective_temperature(&self, model: &str, requested: Option<f32>) -> Option<f32> {
        sampling_temperature(model, requested)
    }

    fn supports_caching(&self) -> bool {
        true
    }
}

/// Build the JSON request body for /v1/messages.
///
/// When `cache_system` is true and a system prompt is present, emits `system`
/// as a single-block array with `cache_control: {type: ephemeral}` (per spec
/// §5.2 caching invariants). When `cache_user_prefix` is `Some(n)`, splits
/// the user content at byte n and emits a two-block content array with the
/// breakpoint on the prefix block. When neither hint is set, emits the
/// legacy shape: `system` as a plain string, `content` as a plain string.
///
/// The `stream` flag adds `"stream": true` for SSE responses.
///
/// LIMITATION: `cache_user_prefix` is a byte offset. If it falls in the
/// middle of a multi-byte UTF-8 codepoint, the slice operations below will
/// panic. The `n > 0 && n < req.user.len()` guard ensures the offset is
/// in-range but does not enforce a UTF-8 char boundary. No call site sets
/// `cache_user_prefix` today (P3 Tasks 6-7 only set `cache_system`), so
/// this is a known followup, not an immediate hazard.
fn build_request_body(
    req: &ChatRequest<'_>,
    temperature: Option<f32>,
    stream: bool,
) -> serde_json::Value {
    use serde_json::json;

    let max_tokens = if req.max_tokens == 0 {
        DEFAULT_MAX_TOKENS
    } else {
        req.max_tokens
    };

    // System: array form (with cache_control) only when cache_system && system present.
    let system_value = match (req.cache_system, req.system) {
        (true, Some(s)) => json!([
            {"type": "text", "text": s, "cache_control": {"type": "ephemeral"}}
        ]),
        (_, Some(s)) => json!(s),
        (_, None) => serde_json::Value::Null,
    };

    // User content: two-block array (cached prefix + volatile suffix) only when
    // cache_user_prefix is Some and the offset is in range. Otherwise plain string.
    let content_value = match req.cache_user_prefix {
        Some(n) if n > 0 && n < req.user.len() && req.user.is_char_boundary(n) => {
            let prefix = &req.user[..n];
            let suffix = &req.user[n..];
            json!([
                {"type": "text", "text": prefix, "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": suffix},
            ])
        }
        _ => json!(req.user),
    };

    let mut body = json!({
        "model": req.model,
        "max_tokens": max_tokens,
        "messages": [{"role": "user", "content": content_value}],
        "thinking": {"type": "disabled"},
    });

    let map = body.as_object_mut().unwrap();
    if !system_value.is_null() {
        map.insert("system".into(), system_value);
    }
    if let Some(t) = temperature {
        map.insert("temperature".into(), json!(t));
    }
    if !req.stop.is_empty() {
        map.insert("stop_sequences".into(), json!(req.stop));
    }
    if stream {
        map.insert("stream".into(), json!(true));
    }
    body
}

/// Parsed SSE event variants we care about. Everything else maps to Ignore.
enum SseEvent {
    TextDelta(String),
    /// `message_delta`: what the final chunk will carry.
    Ending {
        usage: Option<Usage>,
        truncated: bool,
    },
    Stop,
    Ignore,
    /// The server's own `error` event: `<type>: <message>`.
    Failed(String),
    /// A block that could not be read.
    Error(anyhow::Error),
}

/// Why a stream failed when its `error` event gave no reason.
const UNKNOWN_ERROR: &str = "unknown error";

fn stream_failed(message: String) -> anyhow::Error {
    BackendError::StreamFailed {
        provider: "anthropic",
        message,
    }
    .into()
}

/// Parse one SSE block (`event: <name>\ndata: <json>\n\n`).
/// Multi-line `data:` is concatenated per spec; we expect Anthropic to send
/// a single `data:` line per event.
fn parse_sse_block(block: &str, model: &str) -> SseEvent {
    let mut data = String::new();
    let mut is_error = false;
    for line in block.lines() {
        if let Some(name) = line.strip_prefix("event:") {
            is_error = name.trim() == "error";
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let payload = rest.strip_prefix(' ').unwrap_or(rest);
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(payload);
        }
    }
    if data.is_empty() && !is_error {
        return SseEvent::Ignore;
    }
    let v: serde_json::Value = match serde_json::from_str(&data) {
        Ok(v) => v,
        Err(_) if is_error => return SseEvent::Failed(UNKNOWN_ERROR.into()),
        Err(e) => {
            return SseEvent::Error(
                BackendError::BadResponse {
                    provider: "anthropic",
                    message: format!("SSE data not JSON: {e} ({data:?})"),
                }
                .into(),
            );
        }
    };
    match v.get("type").and_then(|t| t.as_str()) {
        kind if is_error || kind == Some("error") => {
            let error = serde_json::from_value::<ApiError>(v)
                .unwrap_or_default()
                .error;
            SseEvent::Failed(if error.kind.is_empty() && error.message.is_empty() {
                UNKNOWN_ERROR.into()
            } else {
                format!("{}: {}", error.kind, error.message)
            })
        }
        Some("content_block_delta") => {
            let text = v
                .get("delta")
                .and_then(|d| {
                    if d.get("type").and_then(|t| t.as_str()) == Some("text_delta") {
                        d.get("text").and_then(|t| t.as_str())
                    } else {
                        None
                    }
                })
                .unwrap_or("")
                .to_string();
            if text.is_empty() {
                SseEvent::Ignore
            } else {
                SseEvent::TextDelta(text)
            }
        }
        Some("message_delta") => {
            let count =
                |u: &serde_json::Value, key: &str| u.get(key).and_then(|x| x.as_u64()).unwrap_or(0);
            SseEvent::Ending {
                usage: v.get("usage").filter(|u| u.is_object()).map(|u| Usage {
                    input_tokens: count(u, "input_tokens"),
                    output_tokens: count(u, "output_tokens"),
                    cache_creation_input_tokens: count(u, "cache_creation_input_tokens"),
                    cache_read_input_tokens: count(u, "cache_read_input_tokens"),
                    provider: "anthropic",
                    model: model.into(),
                }),
                truncated: v.pointer("/delta/stop_reason").and_then(|r| r.as_str())
                    == Some(STOP_MAX_TOKENS),
            }
        }
        Some("message_stop") => SseEvent::Stop,
        _ => SseEvent::Ignore,
    }
}

/// Map an HTTP error response to the appropriate BackendError variant.
fn map_error(status: reqwest::StatusCode, body: &str, model: &str) -> BackendError {
    let parsed: Option<ApiError> = serde_json::from_str(body).ok();
    match status.as_u16() {
        401 => BackendError::Unauthorized {
            provider: "anthropic",
        },
        404 => BackendError::ModelNotFound {
            provider: "anthropic",
            model: model.into(),
        },
        429 => BackendError::RateLimited {
            provider: "anthropic",
            retry_after_secs: None,
        },
        s @ 500..=599 => BackendError::ServerError {
            provider: "anthropic",
            status: s,
        },
        _ => BackendError::BadResponse {
            provider: "anthropic",
            message: parsed
                .map(|p| format!("{}: {}", p.error.kind, p.error.message))
                .unwrap_or_else(|| format!("status {status}: {body}")),
        },
    }
}

#[cfg(test)]
mod stream_end_tests;
#[cfg(test)]
mod tests;
