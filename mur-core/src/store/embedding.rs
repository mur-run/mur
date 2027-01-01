//! Embedding generation via Ollama or OpenAI API.

use anyhow::{Context, Result};
use mur_agent_runtime::sandbox::reqwest_guard::{error_reply, json_reply, url_origin};
use serde::{Deserialize, Serialize};

/// Embedding provider configuration.
#[derive(Debug, Clone)]
pub struct EmbeddingConfig {
    pub provider: EmbeddingProvider,
    pub model: String,
    #[allow(dead_code)] // Used by callers to pass dimensions to VectorStore
    pub dimensions: usize,
    /// Max texts per embedding API request (controls model-server RAM).
    pub batch_size: usize,
}

#[derive(Debug, Clone)]
pub enum EmbeddingProvider {
    Ollama {
        base_url: String,
    },
    OpenAI {
        api_key: String,
        base_url: String,
        /// Why the key is empty, when a key *was* configured but could not be
        /// resolved. `None` means no key was configured at all — a legitimate
        /// setup for a local OpenAI-compatible server that takes no auth.
        ///
        /// Carried all the way to the HTTP error so the reason travels with
        /// the failure instead of only reaching a log the caller never reads
        /// (an MCP server's stderr is drained at `debug` by its supervisor).
        key_hint: Option<String>,
    },
}

/// Resolve the OpenAI-compatible API key from `api_key_ref`, then
/// `api_key_env`, then `OPENAI_API_KEY`.
///
/// Returns the key plus a diagnostic hint. An empty key with no hint is
/// legitimate (a local server with auth disabled); an empty key *with* a hint
/// is a misconfiguration that used to degrade silently into sending
/// `Authorization: Bearer ` and getting an unexplained 401 back.
fn resolve_api_key(cfg: &mur_common::config::Config) -> (String, Option<String>) {
    let emb = &cfg.embedding;
    let mut misses: Vec<String> = Vec::new();

    if let Some(raw) = emb.api_key_ref.as_deref().filter(|s| !s.trim().is_empty()) {
        match raw.parse::<mur_common::secret::SecretRef>() {
            Ok(sref) => match sref.resolve_to_string_blocking() {
                Some(key) if !key.is_empty() => return (key, None),
                Some(_) => misses.push(format!(
                    "api_key_ref `{}` resolved to an empty secret",
                    sref.label()
                )),
                // Re-resolve purely to recover the error text for the hint;
                // only ever runs on the path that already failed.
                None => {
                    let why = sref
                        .resolve_blocking()
                        .err()
                        .map(|e| e.log_reason())
                        .unwrap_or_else(|| "not found".into());
                    misses.push(format!(
                        "api_key_ref `{}` did not resolve ({why})",
                        sref.label()
                    ));
                }
            },
            // Not `raw`: it may be a key pasted in place of a ref.
            Err(e) => misses.push(format!("api_key_ref is not usable ({e})")),
        }
    }

    if let Some(name) = emb.api_key_env.as_deref().filter(|s| !s.trim().is_empty()) {
        match std::env::var(name) {
            Ok(v) if !v.is_empty() => {
                if !misses.is_empty() {
                    tracing::warn!(
                        misses = misses.join("; "),
                        env = name,
                        "embedding: falling back to api_key_env"
                    );
                }
                return (v, None);
            }
            _ => misses.push(format!(
                "api_key_env `{}` is unset in this process",
                mur_common::secret::env_name_label(name)
            )),
        }
    }

    if let Ok(v) = std::env::var("OPENAI_API_KEY")
        && !v.is_empty()
    {
        return (v, None);
    }

    if misses.is_empty() {
        return (String::new(), None);
    }

    let hint = format!(
        "no embedding API key: {}. A background agent process cannot always \
         reach the OS keychain — set the key in the environment of whatever \
         launches it, or run `mur doctor`",
        misses.join("; ")
    );
    // `debug`, not `warn`: this runs on every `EmbeddingConfig::from_config`,
    // before any request — and a local server (oMLX, LM Studio) commonly
    // accepts no key at all, so a configured-but-unset env var is often
    // harmless. When it does matter, the hint rides `key_hint` into the
    // HTTP error (`embed_error`), which is where the user actually looks.
    tracing::debug!("{hint}");
    (String::new(), Some(hint))
}

impl EmbeddingConfig {
    /// Create from the global mur config.
    pub fn from_config(cfg: &mur_common::config::Config) -> Self {
        let provider = match cfg.embedding.provider.as_str() {
            "openai" | "gemini" | "anthropic" | "voyage" | "omlx" | "mlx" => {
                let (api_key, key_hint) = resolve_api_key(cfg);
                let base_url = cfg
                    .embedding
                    .openai_url
                    .clone()
                    .unwrap_or_else(|| "https://api.openai.com/v1".into());
                EmbeddingProvider::OpenAI {
                    api_key,
                    base_url,
                    key_hint,
                }
            }
            _ => EmbeddingProvider::Ollama {
                base_url: cfg
                    .embedding
                    .ollama_endpoint
                    .clone()
                    .unwrap_or_else(|| mur_common::config::DEFAULT_OLLAMA_ENDPOINT.to_string()),
            },
        };
        Self {
            provider,
            model: cfg.embedding.model.clone(),
            dimensions: cfg.embedding.dimensions,
            batch_size: cfg.sources_global.embedding_batch_size,
        }
    }
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        Self {
            provider: EmbeddingProvider::Ollama {
                base_url: "http://localhost:11434".into(),
            },
            model: "qwen3-embedding:0.6b".into(),
            dimensions: 1024,
            batch_size: 32,
        }
    }
}

/// Generate an embedding vector for the given text.
pub async fn embed(text: &str, config: &EmbeddingConfig) -> Result<Vec<f32>> {
    match &config.provider {
        EmbeddingProvider::Ollama { base_url } => embed_ollama(text, base_url, &config.model).await,
        EmbeddingProvider::OpenAI {
            api_key,
            base_url,
            key_hint,
        } => embed_openai(text, base_url, api_key, key_hint.as_deref(), &config.model).await,
    }
}

/// Batch embed multiple texts. Uses native batch API for Ollama, sequential for OpenAI.
pub async fn embed_batch(texts: &[String], config: &EmbeddingConfig) -> Result<Vec<Vec<f32>>> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    match &config.provider {
        EmbeddingProvider::Ollama { base_url } => {
            embed_ollama_batch(texts, base_url, &config.model).await
        }
        EmbeddingProvider::OpenAI {
            api_key,
            base_url,
            key_hint,
        } => embed_openai_batch(texts, base_url, api_key, key_hint.as_deref(), &config.model).await,
    }
}

/// The request body is the user's notes, and a 307/308 re-sends it, so a
/// redirect to another origin is not followed.
fn embed_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(mur_agent_runtime::sandbox::reqwest_guard::same_origin_redirect_policy())
        .build()
        .context("building the embedding HTTP client")
}

fn ensure_not_redirected(resp: &reqwest::Response) -> Result<()> {
    if let Some(refused) = mur_agent_runtime::sandbox::reqwest_guard::refused_redirect(resp) {
        anyhow::bail!(
            "Embed API: {refused}; if the server has moved, update the embedding endpoint in the MUR config"
        );
    }
    Ok(())
}

// ─── Ollama ──────────────────────────────────────────────────────

/// How long Ollama should keep the embedding model resident after a request.
/// Without this, Ollama unloads the model after its default idle timeout, so
/// every `mur project search` after a pause pays a multi-second model-load cost.
/// Keeping it warm makes repeated searches feel interactive.
const EMBED_KEEP_ALIVE: &str = "15m";

#[derive(Serialize)]
struct OllamaEmbedRequest {
    model: String,
    input: String,
    keep_alive: &'static str,
}

#[derive(Deserialize)]
struct OllamaEmbedResponse {
    embeddings: Vec<Vec<f32>>,
}

async fn embed_ollama(text: &str, base_url: &str, model: &str) -> Result<Vec<f32>> {
    let client = embed_client()?;
    let resp = client
        .post(format!("{}/api/embed", base_url))
        .json(&OllamaEmbedRequest {
            model: model.into(),
            input: text.into(),
            keep_alive: EMBED_KEEP_ALIVE,
        })
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("calling Ollama embed API at {}", url_origin(base_url)))?;

    ensure_not_redirected(&resp)?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = error_reply(resp, base_url, &[]).await;
        anyhow::bail!(
            "Ollama API error {status} at {}: {body}",
            url_origin(base_url)
        );
    }

    let data: OllamaEmbedResponse = json_reply(resp, base_url, &[])
        .await
        .context("parsing Ollama response")?;
    data.embeddings
        .into_iter()
        .next()
        .context("no embedding returned")
}

async fn embed_ollama_batch(
    texts: &[String],
    base_url: &str,
    model: &str,
) -> Result<Vec<Vec<f32>>> {
    let client = embed_client()?;
    let resp = client
        .post(format!("{}/api/embed", base_url))
        .json(&serde_json::json!({
            "model": model,
            "input": texts,
            "keep_alive": EMBED_KEEP_ALIVE,
        }))
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("calling Ollama batch embed API at {}", url_origin(base_url)))?;

    ensure_not_redirected(&resp)?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = error_reply(resp, base_url, &[]).await;
        anyhow::bail!(
            "Ollama API error {status} at {}: {body}",
            url_origin(base_url)
        );
    }

    let data: OllamaEmbedResponse = json_reply(resp, base_url, &[])
        .await
        .context("parsing Ollama batch response")?;
    Ok(data.embeddings)
}

// ─── OpenAI ─────────────────────────────────────────────────────

#[derive(Serialize)]
struct OpenAIEmbedRequest {
    model: String,
    input: Vec<String>,
}

#[derive(Deserialize)]
struct OpenAIEmbedResponse {
    data: Vec<OpenAIEmbedData>,
}

#[derive(Deserialize)]
struct OpenAIEmbedData {
    embedding: Vec<f32>,
}

/// Attach `Authorization` only when a key is actually present.
///
/// An empty key means no auth was configured; sending `Bearer ` turns a
/// working no-auth local server into a 401.
fn with_auth(req: reqwest::RequestBuilder, api_key: &str) -> reqwest::RequestBuilder {
    if api_key.is_empty() {
        req
    } else {
        req.header("Authorization", format!("Bearer {api_key}"))
    }
}

async fn embed_error(
    resp: reqwest::Response,
    base_url: &str,
    api_key: &str,
    key_hint: Option<&str>,
) -> anyhow::Error {
    let url = url_origin(base_url);
    let status = resp.status();
    let body = error_reply(resp, base_url, &[api_key]).await;
    match key_hint {
        Some(h) => anyhow::anyhow!("Embed API error {status} at {url}: {body} — {h}"),
        None => anyhow::anyhow!("Embed API error {status} at {url}: {body}"),
    }
}

async fn embed_openai(
    text: &str,
    base_url: &str,
    api_key: &str,
    key_hint: Option<&str>,
    model: &str,
) -> Result<Vec<f32>> {
    let client = embed_client()?;
    let url = format!("{}/embeddings", base_url.trim_end_matches('/'));
    let resp = with_auth(client.post(&url), api_key)
        .json(&OpenAIEmbedRequest {
            model: model.into(),
            input: vec![text.to_string()],
        })
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("calling embed API at {}", url_origin(&url)))?;

    ensure_not_redirected(&resp)?;
    if !resp.status().is_success() {
        return Err(embed_error(resp, base_url, api_key, key_hint).await);
    }

    let data: OpenAIEmbedResponse = json_reply(resp, base_url, &[api_key])
        .await
        .context("parsing embed response")?;
    data.data
        .into_iter()
        .next()
        .map(|d| d.embedding)
        .context("no embedding returned")
}

async fn embed_openai_batch(
    texts: &[String],
    base_url: &str,
    api_key: &str,
    key_hint: Option<&str>,
    model: &str,
) -> Result<Vec<Vec<f32>>> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let client = embed_client()?;
    let url = format!("{}/embeddings", base_url.trim_end_matches('/'));
    let resp = with_auth(client.post(&url), api_key)
        .json(&OpenAIEmbedRequest {
            model: model.into(),
            input: texts.to_vec(),
        })
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("calling embed API at {}", url_origin(&url)))?;

    ensure_not_redirected(&resp)?;
    if !resp.status().is_success() {
        return Err(embed_error(resp, base_url, api_key, key_hint).await);
    }

    let data: OpenAIEmbedResponse = json_reply(resp, base_url, &[api_key])
        .await
        .context("parsing embed response")?;
    let embeddings: Vec<Vec<f32>> = data.data.into_iter().map(|d| d.embedding).collect();
    if embeddings.len() != texts.len() {
        anyhow::bail!(
            "Embed API returned {} embeddings but {} were requested",
            embeddings.len(),
            texts.len()
        );
    }
    Ok(embeddings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_common::config::Config;

    fn cfg_with(provider: &str, url: Option<&str>, env: Option<&str>) -> Config {
        let mut cfg = Config::default();
        cfg.embedding.provider = provider.into();
        cfg.embedding.openai_url = url.map(str::to_string);
        cfg.embedding.api_key_env = env.map(str::to_string);
        cfg
    }

    #[test]
    fn omlx_provider_uses_custom_base_url() {
        let cfg = cfg_with(
            "omlx",
            Some("http://localhost:8000/v1"),
            Some("OMLX_API_KEY"),
        );
        let ec = EmbeddingConfig::from_config(&cfg);
        match ec.provider {
            EmbeddingProvider::OpenAI { base_url, .. } => {
                assert_eq!(base_url, "http://localhost:8000/v1");
            }
            _ => panic!("expected OpenAI variant for provider=omlx"),
        }
    }

    #[test]
    fn openai_provider_defaults_to_canonical_base_url() {
        let cfg = cfg_with("openai", None, Some("OPENAI_API_KEY"));
        let ec = EmbeddingConfig::from_config(&cfg);
        match ec.provider {
            EmbeddingProvider::OpenAI { base_url, .. } => {
                assert_eq!(base_url, "https://api.openai.com/v1");
            }
            _ => panic!("expected OpenAI variant"),
        }
    }

    #[test]
    fn ollama_provider_unchanged_by_openai_url() {
        let cfg = cfg_with("ollama", Some("http://example.com"), None);
        let ec = EmbeddingConfig::from_config(&cfg);
        assert!(
            matches!(ec.provider, EmbeddingProvider::Ollama { .. }),
            "ollama provider must produce Ollama variant regardless of openai_url"
        );
    }

    #[test]
    fn from_config_prefers_api_key_ref() {
        let mut envg = mur_common::test_env::EnvGuard::hold();
        envg.set_var("MUR_TEST_EMB_REF", "emb-key");
        let mut cfg = mur_common::config::Config::default();
        cfg.embedding.provider = "openai".into();
        cfg.embedding.api_key_ref = Some("env:MUR_TEST_EMB_REF".into());
        let ec = EmbeddingConfig::from_config(&cfg);
        match ec.provider {
            EmbeddingProvider::OpenAI {
                api_key, key_hint, ..
            } => {
                assert_eq!(api_key, "emb-key");
                assert!(key_hint.is_none(), "a resolved key must carry no hint");
            }
            _ => panic!("expected OpenAI provider"),
        }
        envg.unset_var("MUR_TEST_EMB_REF");
    }

    /// The bug behind the unexplained `401 API key required`: a configured
    /// `api_key_ref` that fails to resolve (a background agent process that
    /// cannot reach the keychain) used to fall through to an empty key and
    /// send `Authorization: Bearer `. The reason must survive to the caller.
    ///
    /// Both env-key tests below blank `OPENAI_API_KEY` rather than removing
    /// it, so they are deterministic whatever the ambient environment holds.
    /// Nothing else in this crate reads that variable.
    #[test]
    fn unresolvable_key_ref_yields_hint_instead_of_silent_empty_key() {
        let mut envg = mur_common::test_env::EnvGuard::hold();
        envg.set_var("OPENAI_API_KEY", "");
        envg.unset_var("MUR_TEST_EMB_ABSENT");
        let mut cfg = mur_common::config::Config::default();
        cfg.embedding.provider = "omlx".into();
        cfg.embedding.api_key_ref = Some("env:MUR_TEST_EMB_ABSENT".into());
        cfg.embedding.api_key_env = Some("MUR_TEST_EMB_ABSENT".into());
        match EmbeddingConfig::from_config(&cfg).provider {
            EmbeddingProvider::OpenAI {
                api_key, key_hint, ..
            } => {
                assert!(api_key.is_empty());
                let hint = key_hint.expect("unresolvable ref must produce a hint");
                assert!(
                    hint.contains("env:MUR_TEST_EMB_ABSENT"),
                    "hint must name the ref that failed, got: {hint}"
                );
                assert!(
                    hint.contains("MUR_TEST_EMB_ABSENT` is unset"),
                    "hint must also report the env fallback miss, got: {hint}"
                );
            }
            _ => panic!("expected OpenAI provider"),
        }
    }

    /// The hint ends up in the HTTP error, which users and agents read.
    #[cfg(unix)]
    #[test]
    fn key_hint_never_quotes_a_pasted_key_or_a_command_line() {
        let mut envg = mur_common::test_env::EnvGuard::hold();
        envg.set_var("OPENAI_API_KEY", "");
        for (key_ref, why) in [
            ("sk-hunter2", "missing scheme"),
            ("hunter2:tail", "unknown scheme"),
            ("cmd:false --token=hunter2", "cmd failed with status 1"),
            ("cmd:true --token=hunter2", "resolved to an empty secret"),
        ] {
            let mut cfg = mur_common::config::Config::default();
            cfg.embedding.provider = "openai".into();
            cfg.embedding.api_key_ref = Some(key_ref.into());
            let (key, hint) = resolve_api_key(&cfg);
            let hint = hint.expect("an unusable ref must produce a hint");
            assert!(key.is_empty());
            assert!(hint.contains(why), "{hint}");
            assert!(!hint.contains("hunter2"), "{hint}");
        }
    }

    /// The hint ends up in the HTTP error, so a key pasted into either field
    /// must not be in it.
    #[test]
    fn a_key_pasted_into_a_key_field_is_not_in_the_hint() {
        let mut envg = mur_common::test_env::EnvGuard::hold();
        envg.set_var("OPENAI_API_KEY", "");
        for pasted in ["env:sk-hunter2", "file:sk-hunter2", "sk-hunter2"] {
            let mut cfg = mur_common::config::Config::default();
            cfg.embedding.api_key_ref = Some(pasted.into());
            cfg.embedding.api_key_env = Some("sk-hunter2".into());
            let hint = resolve_api_key(&cfg).1.expect("a hint");
            assert!(!hint.contains("hunter2"), "{hint}");
            assert!(hint.contains("api_key_ref"), "{hint}");
            assert!(hint.contains("api_key_env"), "{hint}");
        }
    }

    /// No key configured at all is a legitimate setup (a local
    /// OpenAI-compatible server with auth disabled) — no hint, and the
    /// request must go out without an `Authorization` header.
    #[test]
    fn no_key_configured_is_not_an_error() {
        let mut envg = mur_common::test_env::EnvGuard::hold();
        envg.set_var("OPENAI_API_KEY", "");
        let mut cfg = mur_common::config::Config::default();
        cfg.embedding.provider = "omlx".into();
        match EmbeddingConfig::from_config(&cfg).provider {
            EmbeddingProvider::OpenAI {
                api_key, key_hint, ..
            } => {
                assert!(api_key.is_empty());
                assert!(key_hint.is_none(), "an unconfigured key is not a failure");
            }
            _ => panic!("expected OpenAI provider"),
        }
    }

    #[test]
    fn with_auth_omits_header_when_key_is_empty() {
        let client = reqwest::Client::new();
        let built = with_auth(client.post("http://127.0.0.1/v1/embeddings"), "")
            .build()
            .unwrap();
        assert!(
            built.headers().get("Authorization").is_none(),
            "an empty key must send no Authorization header"
        );
        let built = with_auth(client.post("http://127.0.0.1/v1/embeddings"), "k")
            .build()
            .unwrap();
        assert_eq!(built.headers()["Authorization"], "Bearer k");
    }

    /// A 307 re-sends the body, so following one would hand the user's notes
    /// to whatever host the server names.
    #[tokio::test]
    async fn notes_do_not_follow_a_redirect_to_another_origin() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
        let dest = MockServer::start().await;
        let origin = MockServer::start().await;
        Mock::given(any())
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/moved", dest.uri()).as_str()),
            )
            .mount(&origin)
            .await;

        let ollama = EmbeddingProvider::Ollama {
            base_url: origin.uri(),
        };
        let openai = EmbeddingProvider::OpenAI {
            api_key: "k".into(),
            base_url: origin.uri(),
            key_hint: None,
        };
        let mut errors = Vec::new();
        for provider in [ollama, openai] {
            let config = EmbeddingConfig {
                provider,
                ..Default::default()
            };
            errors.push(embed("note", &config).await.unwrap_err());
            errors.push(embed_batch(&["note".into()], &config).await.unwrap_err());
        }

        let sent = origin.received_requests().await.unwrap();
        assert_eq!(sent.len(), errors.len(), "each call must reach the origin");
        let leaked = dest.received_requests().await.unwrap();
        assert!(leaked.is_empty(), "the second origin saw {leaked:?}");
        for e in errors {
            let msg = format!("{e:#}");
            assert!(msg.contains(&dest.uri()), "does not name the target: {msg}");
        }
    }

    /// These errors are logged, and a custom endpoint's URL may carry its key.
    #[tokio::test]
    async fn a_failed_call_names_the_host_but_not_the_key() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
        const KEY: &str = "k-must-not-leak";
        let refusing = MockServer::start().await;
        Mock::given(any())
            .respond_with(|r: &wiremock::Request| {
                // An error page often repeats the URL it was asked for.
                ResponseTemplate::new(500).set_body_string(format!("bad gateway: {}", r.url))
            })
            .mount(&refusing)
            .await;
        let not_json = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&not_json)
            .await;
        let wrong_type = MockServer::start().await;
        Mock::given(any())
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "embeddings": KEY, "data": KEY })),
            )
            .mount(&wrong_type)
            .await;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = l.local_addr().unwrap();
        drop(l);

        let unreadable = [*not_json.address(), *wrong_type.address()];
        for addr in [dead, *refusing.address(), unreadable[0], unreadable[1]] {
            let base_url = format!("http://user:{KEY}@{addr}/{KEY}");
            let ollama = EmbeddingProvider::Ollama {
                base_url: base_url.clone(),
            };
            let openai = EmbeddingProvider::OpenAI {
                api_key: String::new(),
                base_url,
                key_hint: None,
            };
            let names_host = !unreadable.contains(&addr);
            for provider in [ollama, openai] {
                let config = EmbeddingConfig {
                    provider,
                    ..Default::default()
                };
                for e in [
                    embed("note", &config).await.unwrap_err(),
                    embed_batch(&["note".into()], &config).await.unwrap_err(),
                ] {
                    let text = format!("{e:#}\n{e:?}");
                    assert!(!text.contains(KEY), "{text}");
                    assert!(!names_host || text.contains(&addr.to_string()), "{text}");
                    let refused = addr == *refusing.address();
                    assert!(!refused || text.contains("bad gateway"), "{text}");
                    let mistyped = addr == *wrong_type.address();
                    assert!(!mistyped || text.contains("expected a sequence"), "{text}");
                }
            }
        }
    }

    /// The API key is not in the URL, so it has to be masked in its own right.
    #[tokio::test]
    async fn a_server_that_repeats_the_api_key_does_not_get_it_logged() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
        const API_KEY: &str = "sk-only-in-the-header";
        for (status, reason) in [(401, "401"), (200, "expected a sequence")] {
            let server = MockServer::start().await;
            let reply = serde_json::json!({ "data": format!("bad key {API_KEY}") });
            Mock::given(any())
                .respond_with(ResponseTemplate::new(status).set_body_json(reply))
                .mount(&server)
                .await;
            let config = EmbeddingConfig {
                provider: EmbeddingProvider::OpenAI {
                    api_key: API_KEY.into(),
                    base_url: server.uri(),
                    key_hint: None,
                },
                ..Default::default()
            };
            for e in [
                embed("note", &config).await.unwrap_err(),
                embed_batch(&["note".into()], &config).await.unwrap_err(),
            ] {
                let text = format!("{e:#}\n{e:?}");
                assert!(!text.contains(API_KEY), "{text}");
                assert!(text.contains("bad key [redacted]"), "{text}");
                assert!(text.contains(reason), "{text}");
            }
        }
    }
}
