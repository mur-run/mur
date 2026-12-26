//! Per-stage backend listing + cloud-provider probing for
//! `mur conversations doctor`.
//!
//! Split out of `doctor.rs` into its own sibling module (rather than grown
//! inline) to keep `doctor.rs` and `mod.rs` under the repo's 800-line cap —
//! `mod.rs` is already over it. Two independent features live here:
//!
//! 1. `stage_backend_rows` / `render_stage_backends_table` — names all six
//!    real call sites (`ask.generate`, `ask.rewriter`, `compact.extractive`,
//!    `compact.abstractive`, `rollup.extractive`, `rollup.abstractive`) next
//!    to the provider/model/endpoint each resolves to today, and whether
//!    that's an explicit per-stage override (`[pinned]`) or inherited from
//!    the smart slot `config.llm` (`[follows smart]`).
//! 2. `probe_and_print_cloud_backends` — extends doctor's cloud-provider
//!    probing beyond anthropic-only (previously `doctor.rs` filtered
//!    `|b| b.provider == "anthropic"`, so an `openai`-provider backend
//!    pointed at a local runtime such as omlx was silently skipped and
//!    misreported as "no cloud providers in active config"). `openai` and
//!    `openrouter` now get a live `GET {endpoint}/models` listing check;
//!    `anthropic` keeps its existing key-check + live reachability probe;
//!    `gemini` gets the key-check only — deliberately no live call, to avoid
//!    a billable API hit from a health check.
//!
//! Both features derive their input from the SAME already-computed
//! `collect_backend_configs(&cfg)` list `doctor.rs` already builds — the
//! deduped set of the six real per-stage resolved backends — never from
//! `cfg.llm` (the smart slot) directly. That is what keeps an unused
//! provider or endpoint from ever turning doctor red (fix round 1, finding
//! 1's sibling guarantee, extended to cloud providers here).

use std::time::Duration;

use mur_agent_runtime::sandbox::reqwest_guard::{error_with_origin, url_origin};
use mur_common::config::{BackendConfig, Config};

use crate::conversations::backend::factory::{default_endpoint, resolve_api_key};
use crate::model_discovery::parse_models_response;

/// One row of the `conversations backends` listing: which real call site
/// (`stage`), what it resolves to (`backend`), and whether that's an
/// explicit per-stage override (`pinned = true`) or inherited from the
/// smart slot (`config.llm`, `pinned = false`).
#[derive(Debug)]
pub(super) struct StageBackendRow {
    pub(super) stage: &'static str,
    pub(super) backend: BackendConfig,
    pub(super) pinned: bool,
}

/// Resolves all six conversations-pipeline call sites against `cfg`, using
/// the same `effective_*_backend` resolvers the pipeline itself calls at
/// runtime (`mur-common::config`) — so this listing can never drift from
/// what the pipeline actually dials.
pub(super) fn stage_backend_rows(cfg: &Config) -> Vec<StageBackendRow> {
    vec![
        StageBackendRow {
            stage: "ask.generate",
            pinned: cfg.conversations.ask.backend.is_some(),
            backend: cfg.conversations.ask.effective_backend(&cfg.llm),
        },
        StageBackendRow {
            stage: "ask.rewriter",
            pinned: cfg.conversations.ask.rewriter_backend.is_some(),
            backend: cfg.conversations.ask.effective_rewriter_backend(&cfg.llm),
        },
        StageBackendRow {
            stage: "compact.extractive",
            pinned: cfg.conversations.compact.extractive_backend.is_some(),
            backend: cfg
                .conversations
                .compact
                .effective_extractive_backend(&cfg.llm),
        },
        StageBackendRow {
            stage: "compact.abstractive",
            pinned: cfg.conversations.compact.abstractive_backend.is_some(),
            backend: cfg
                .conversations
                .compact
                .effective_abstractive_backend(&cfg.llm),
        },
        StageBackendRow {
            stage: "rollup.extractive",
            pinned: cfg.conversations.rollup.extractive_backend.is_some(),
            backend: cfg
                .conversations
                .rollup
                .effective_extractive_backend(&cfg.llm),
        },
        StageBackendRow {
            stage: "rollup.abstractive",
            pinned: cfg.conversations.rollup.abstractive_backend.is_some(),
            backend: cfg
                .conversations
                .rollup
                .effective_abstractive_backend(&cfg.llm),
        },
    ]
}

/// The endpoint a row's backend will actually dial when `BackendConfig.endpoint`
/// is `None`. Delegates entirely to `factory::default_endpoint` — the single
/// source of truth `build_raw` itself dials through — rather than keeping a
/// second copy of the provider match here. (Fix round 1: the two used to be
/// separate copies of the same match; a provider added to one without the
/// other let doctor silently print a fallback string for a provider that
/// actually dials fine.)
fn resolved_endpoint(b: &BackendConfig) -> String {
    b.endpoint.clone().unwrap_or_else(|| {
        default_endpoint(&b.provider)
            .map(str::to_string)
            .unwrap_or_else(|| format!("(no default endpoint for {})", b.provider))
    })
}

/// `endpoint` as doctor and preflight print it: without the username,
/// password, query and long path segments, any of which can hold a key.
pub(super) fn shown_endpoint(endpoint: &str) -> String {
    let origin = url_origin(endpoint);
    match reqwest::Url::parse(endpoint) {
        Ok(url) if url.origin().is_tuple() => {
            format!("{origin}{}", crate::redirect_note::shown_path(&url))
        }
        // Without a host, the "path" can be the rest of a mistyped URL,
        // password included: `u:pw@h/v1` parses with the scheme `u`.
        _ => origin,
    }
}

/// [`shown_endpoint`] for a backend, keeping the note that stands in for an
/// endpoint when its provider has none.
fn shown_backend_endpoint(b: &BackendConfig) -> String {
    let endpoint = resolved_endpoint(b);
    if b.endpoint.is_none() && default_endpoint(&b.provider).is_none() {
        return endpoint;
    }
    shown_endpoint(&endpoint)
}

/// Renders the `conversations backends` table: header line + one line per
/// row, column widths sized to the widest value actually present so
/// arbitrary provider/model/endpoint strings never get truncated or
/// misaligned. Each returned line (including the last) ends in `\n`, so
/// callers should `print!` rather than `println!` the result.
pub(super) fn render_stage_backends_table(rows: &[StageBackendRow]) -> String {
    let endpoints: Vec<String> = rows
        .iter()
        .map(|r| shown_backend_endpoint(&r.backend))
        .collect();

    let stage_w = rows.iter().map(|r| r.stage.len()).max().unwrap_or(0) + 2;
    let provider_w = rows
        .iter()
        .map(|r| r.backend.provider.len())
        .max()
        .unwrap_or(0)
        + 2;
    let model_w = rows
        .iter()
        .map(|r| r.backend.model.len())
        .max()
        .unwrap_or(0)
        + 2;
    let endpoint_w = endpoints
        .iter()
        .map(|e| e.chars().count())
        .max()
        .unwrap_or(0)
        + 2;

    let mut out = String::from("conversations backends\n");
    for (row, endpoint) in rows.iter().zip(endpoints.iter()) {
        let marker = if row.pinned {
            "[pinned]"
        } else {
            "[follows smart]"
        };
        let stage = row.stage;
        let provider = row.backend.provider.as_str();
        let model = row.backend.model.as_str();
        out.push_str(&format!(
            "  {stage:stage_w$}{provider:provider_w$}{model:model_w$}{endpoint:endpoint_w$}{marker}\n"
        ));
    }
    out
}

/// Cloud-provider backends among `backends` (already scoped to the six real
/// per-stage resolved backends via `collect_backend_configs` — see this
/// module's doc comment). Filtering THIS list, rather than probing every
/// known provider unconditionally, is what keeps an unused provider from
/// ever being reported as a doctor failure.
fn cloud_backends(backends: &[BackendConfig]) -> Vec<&BackendConfig> {
    backends
        .iter()
        .filter(|b| {
            matches!(
                b.provider.as_str(),
                "anthropic" | "gemini" | "openai" | "openrouter"
            )
        })
        .collect()
}

/// Matches the pre-existing anthropic probe's budget — doctor is a quick
/// health check, not a place to hang on a dead endpoint.
const CLOUD_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Prints one probe result per cloud-provider backend actually routed to by
/// a conversations stage. No-ops (with a `·` note) when none are — an idle
/// cloud provider nobody references must not turn doctor red, same
/// discipline as the existing Ollama-endpoint probing.
pub(super) async fn probe_and_print_cloud_backends(backends: &[BackendConfig]) {
    let cloud = cloud_backends(backends);
    if cloud.is_empty() {
        println!("  · no cloud providers in active config (skipping cloud probes)");
        return;
    }
    for b in cloud {
        match b.provider.as_str() {
            "anthropic" => probe_and_print_anthropic(b).await,
            "gemini" => probe_and_print_gemini(b),
            _ => probe_and_print_openai_compatible(b).await,
        }
    }
}

async fn probe_and_print_anthropic(b: &BackendConfig) {
    let key = match resolve_api_key(b) {
        Ok(k) => {
            println!("  ✓ anthropic API key resolved for {}", b.model);
            k
        }
        Err(e) => {
            println!("  ✗ anthropic API key not resolved for {}: {e}", b.model);
            return;
        }
    };
    // Reachability + model-existence probe (non-fatal; doctor never exits
    // non-zero on a failed probe here — only preflight gates on `ok`).
    let endpoint = resolved_endpoint(b);
    let shown = shown_endpoint(&endpoint);
    let probe = tokio::time::timeout(
        CLOUD_PROBE_TIMEOUT,
        get_anthropic_model(&endpoint, &b.model, &key),
    )
    .await;
    match probe {
        Ok(Ok(r)) if r.status().is_success() => {
            println!("  ✓ anthropic model {} reachable at {shown}", b.model);
        }
        Ok(Ok(r)) => {
            println!("{}", anthropic_failure_line(&b.model, &shown, &r));
        }
        Ok(Err(e)) => {
            println!(
                "  ✗ anthropic probe for {} failed: {}",
                b.model,
                error_with_origin(&e)
            );
        }
        Err(_) => {
            println!(
                "  · anthropic probe for {} timed out at {shown} ({}s)",
                b.model,
                CLOUD_PROBE_TIMEOUT.as_secs()
            );
        }
    }
}

fn anthropic_failure_line(model: &str, endpoint: &str, resp: &reqwest::Response) -> String {
    let status = resp.status();
    let line = format!("  ✗ anthropic model {model} returned {status} at {endpoint}");
    match crate::redirect_note::refused_redirect(status, resp.url(), resp.headers()) {
        Some(note) => format!("{line}: {note}"),
        None => line,
    }
}

/// GETs Anthropic's metadata for `model`.
async fn get_anthropic_model(
    endpoint: &str,
    model: &str,
    key: &str,
) -> reqwest::Result<reqwest::Response> {
    let url = format!("{}/v1/models/{model}", endpoint.trim_end_matches('/'));
    // No redirects: reqwest forwards `x-api-key` to another host (#3096).
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .get(&url)
        .header("x-api-key", key)
        .header(
            "anthropic-version",
            crate::model_discovery::ANTHROPIC_VERSION,
        )
        .send()
        .await
}

/// Key-resolution check only — deliberately no live network call. Gemini's
/// API can be billable per-request, and doctor is a read-only health check;
/// unlike anthropic's `/v1/models/{model}` metadata probe (pre-existing,
/// kept as-is), we don't add a new live Gemini call here.
fn probe_and_print_gemini(b: &BackendConfig) {
    match resolve_api_key(b) {
        Ok(_) => println!("  ✓ gemini API key resolved for {}", b.model),
        Err(e) => println!("  ✗ gemini API key not resolved for {}: {e}", b.model),
    }
}

/// Covers `openai` and `openrouter` — including local OpenAI-compatible
/// runtimes (omlx, LM Studio, etc.) dialed via `provider: openai` +
/// `openai_url`. A missing/unresolved key is not fatal here: local runtimes
/// typically need none, so the probe still attempts the call unauthenticated
/// rather than failing closed.
async fn probe_and_print_openai_compatible(b: &BackendConfig) {
    let endpoint = resolved_endpoint(b);
    let shown = shown_endpoint(&endpoint);
    let key = resolve_api_key(b).ok();
    match probe_openai_compatible(&endpoint, &b.model, key.as_deref(), CLOUD_PROBE_TIMEOUT).await {
        OpenAiCompatProbe::Listed {
            model_found: true, ..
        } => {
            println!("  ✓ {} model {} listed at {shown}", b.provider, b.model);
        }
        OpenAiCompatProbe::Listed {
            model_found: false,
            total_models,
        } => {
            println!(
                "  ✗ {} model {} NOT found among {total_models} models listed at {shown}",
                b.provider, b.model
            );
        }
        OpenAiCompatProbe::BadStatus(status) => {
            println!("  ✗ {} {shown}/models returned {status}", b.provider);
        }
        OpenAiCompatProbe::Redirected { status, detail } => {
            println!(
                "  ✗ {} {shown}/models returned {status}: {detail}",
                b.provider
            );
        }
        OpenAiCompatProbe::NetworkError(e) => {
            println!("  ✗ {} probe for {} failed: {e}", b.provider, b.model);
        }
        OpenAiCompatProbe::TimedOut => {
            println!(
                "  · {} probe for {} timed out at {shown} ({}s)",
                b.provider,
                b.model,
                CLOUD_PROBE_TIMEOUT.as_secs()
            );
        }
    }
}

/// Outcome of probing one OpenAI-compatible endpoint's `/models` listing.
#[derive(Debug)]
enum OpenAiCompatProbe {
    /// Endpoint reachable and returned a parseable model list.
    Listed {
        model_found: bool,
        total_models: usize,
    },
    /// Endpoint reachable but returned a non-2xx status.
    BadStatus(reqwest::StatusCode),
    /// Endpoint answered with a redirect; `detail` names the target.
    Redirected {
        status: reqwest::StatusCode,
        detail: String,
    },
    /// Connection/request-level failure (refused, DNS, TLS, ...).
    NetworkError(String),
    /// No response within the probe budget.
    TimedOut,
}

/// GETs `{endpoint}/models` and reports whether `model` is in the returned
/// list. `api_key`, if present, is sent as `Authorization: Bearer` (the
/// convention `conversations::backend::openai::OpenAIBackend` itself uses).
/// Async + `reqwest::Client` (not the blocking `model_discovery::discover_models_for`)
/// specifically so this stays safely callable from a `#[tokio::test]` +
/// `wiremock::MockServer` test without deadlocking on a blocking `.join()`.
async fn probe_openai_compatible(
    endpoint: &str,
    model: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> OpenAiCompatProbe {
    let url = format!("{}/models", endpoint.trim_end_matches('/'));
    // No redirects, like `OpenAIBackend`: following one here would report an
    // endpoint healthy that every real call then fails on.
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(c) => c,
        Err(e) => return OpenAiCompatProbe::NetworkError(e.to_string()),
    };
    let mut req = client.get(&url);
    if let Some(k) = api_key {
        req = req.header("Authorization", format!("Bearer {k}"));
    }
    match tokio::time::timeout(timeout, req.send()).await {
        Ok(Ok(resp)) if resp.status().is_success() => {
            let body = resp.text().await.unwrap_or_default();
            let models = parse_models_response(&body);
            let model_found = models.iter().any(|m| m == model);
            OpenAiCompatProbe::Listed {
                model_found,
                total_models: models.len(),
            }
        }
        Ok(Ok(resp)) => {
            let status = resp.status();
            match crate::redirect_note::refused_redirect(status, resp.url(), resp.headers()) {
                Some(detail) => OpenAiCompatProbe::Redirected { status, detail },
                None => OpenAiCompatProbe::BadStatus(status),
            }
        }
        Ok(Err(e)) => OpenAiCompatProbe::NetworkError(error_with_origin(&e)),
        Err(_) => OpenAiCompatProbe::TimedOut,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_common::config::LlmConfig;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// The exact real-world case this whole change set exists for: a local
    /// omlx runtime configured as the smart slot (`provider: omlx` with no
    /// built-in handling, `openai_url` set), one stage explicitly pinned
    /// elsewhere. Every un-pinned stage must surface the omlx-aliased
    /// `openai` provider at the omlx endpoint, not "no provider"/"unknown".
    #[test]
    fn stage_backend_rows_reports_pinned_vs_follows_smart_with_omlx_provider_alias() {
        let mut cfg = Config {
            llm: LlmConfig {
                provider: "omlx".to_string(),
                model: "Qwen3.5-4B-MLX-4bit".to_string(),
                api_key_env: None,
                api_key_ref: None,
                openai_url: Some("http://127.0.0.1:8000/v1".to_string()),
            },
            ..Default::default()
        };
        cfg.conversations.ask.backend = Some(BackendConfig {
            provider: "openai".to_string(),
            model: "Qwen3.5-4B-MLX-4bit".to_string(),
            endpoint: Some("http://127.0.0.1:8000/v1".to_string()),
            api_key_env: None,
            api_key_ref: None,
            timeout_secs: None,
        });

        let rows = stage_backend_rows(&cfg);
        assert_eq!(rows.len(), 6);
        let by_stage = |s: &str| rows.iter().find(|r| r.stage == s).unwrap();

        let ask_generate = by_stage("ask.generate");
        assert!(ask_generate.pinned, "ask.generate has an explicit override");
        assert_eq!(ask_generate.backend.provider, "openai");
        assert_eq!(
            ask_generate.backend.endpoint.as_deref(),
            Some("http://127.0.0.1:8000/v1")
        );

        for stage in [
            "ask.rewriter",
            "compact.extractive",
            "compact.abstractive",
            "rollup.extractive",
            "rollup.abstractive",
        ] {
            let row = by_stage(stage);
            assert!(!row.pinned, "{stage} should follow smart, not be pinned");
            assert_eq!(
                row.backend.provider, "openai",
                "{stage} must alias omlx -> openai via LlmConfig::to_backend_config"
            );
            assert_eq!(
                row.backend.endpoint.as_deref(),
                Some("http://127.0.0.1:8000/v1"),
                "{stage} must inherit the omlx endpoint"
            );
        }

        let table = render_stage_backends_table(&rows);
        assert!(table.starts_with("conversations backends\n"));

        let ask_generate_line = table.lines().find(|l| l.contains("ask.generate")).unwrap();
        assert!(ask_generate_line.contains("[pinned]"));
        assert!(ask_generate_line.contains("openai"));
        assert!(ask_generate_line.contains("http://127.0.0.1:8000/v1"));

        let ask_rewriter_line = table.lines().find(|l| l.contains("ask.rewriter")).unwrap();
        assert!(ask_rewriter_line.contains("[follows smart]"));
        assert!(ask_rewriter_line.contains("openai"));
    }

    const SECRET_ENDPOINT_TAIL: &str = "/path-s3cret/v1?key=query-s3cret";

    #[test]
    fn shown_endpoint_keeps_the_route_but_no_secret() {
        let raw = format!("https://user:pw-s3cret@gw.example:8443{SECRET_ENDPOINT_TAIL}");
        assert_eq!(shown_endpoint(&raw), "https://gw.example:8443/…/v1");
        assert_eq!(
            shown_endpoint("http://127.0.0.1:8000/v1/"),
            "http://127.0.0.1:8000/v1"
        );
        let mistyped = shown_endpoint("http://user:pw-s3cret@gw.example:80800/v1");
        assert!(!mistyped.contains("s3cret"), "{mistyped}");
        for no_scheme in ["u:pw@h/v1", "localhost:11434"] {
            assert_eq!(shown_endpoint(no_scheme), url_origin(no_scheme));
        }
        assert!(!shown_endpoint("u:pw@h/v1").contains("pw"));
    }

    #[test]
    fn backends_table_hides_endpoint_secrets() {
        let row = |provider: &str, endpoint: Option<String>| StageBackendRow {
            stage: "ask.generate",
            backend: BackendConfig {
                provider: provider.to_string(),
                model: "m".to_string(),
                endpoint,
                api_key_env: None,
                api_key_ref: None,
                timeout_secs: None,
            },
            pinned: true,
        };
        let secret = format!("https://u:pw-s3cret@gw.example{SECRET_ENDPOINT_TAIL}");
        let table =
            render_stage_backends_table(&[row("openai", Some(secret)), row("nonesuch", None)]);
        assert!(table.contains("https://gw.example/…/v1"), "{table}");
        assert!(!table.contains("s3cret"), "{table}");
        assert!(
            table.contains("(no default endpoint for nonesuch)"),
            "{table}"
        );
    }

    /// Nothing listens on port 1, so each probe fails to connect.
    #[tokio::test]
    async fn failed_probes_name_the_host_but_no_secret() {
        let endpoint = format!("http://127.0.0.1:1{SECRET_ENDPOINT_TAIL}");
        let timeout = Duration::from_secs(10);
        let OpenAiCompatProbe::NetworkError(openai) =
            probe_openai_compatible(&endpoint, "m", None, timeout).await
        else {
            panic!("expected NetworkError");
        };
        let super::super::OllamaProbeOutcome::Unreachable(ollama) =
            super::super::probe_ollama_tags(&endpoint, timeout).await
        else {
            panic!("expected Unreachable");
        };
        let leaks: Vec<_> = [openai, ollama]
            .into_iter()
            .filter(|m| m.contains("s3cret") || !m.contains("http://127.0.0.1:1"))
            .collect();
        assert!(leaks.is_empty(), "{leaks:#?}");
    }

    /// Mirrors the pre-existing Ollama-endpoint guarantee (fix round 1,
    /// finding 1): a config where every stage routes to Ollama must never
    /// surface a cloud-provider probe target — an unused provider can't
    /// turn doctor red if it's never in the probe set to begin with.
    #[test]
    fn cloud_backends_empty_when_no_stage_routes_to_a_cloud_provider() {
        let mut cfg = Config::default();
        cfg.llm.provider = "ollama".to_string();
        cfg.llm.model = "qwen3:4b".to_string();
        cfg.llm.api_key_env = None;
        let backends = super::super::collect_backend_configs(&cfg);
        assert!(
            cloud_backends(&backends).is_empty(),
            "an all-ollama config must not surface any cloud-provider probe target"
        );
    }

    /// The other half of the same guarantee: once a stage DOES route to
    /// openai/openrouter, both must show up (this is the extension over the
    /// old anthropic-only filter).
    #[test]
    fn cloud_backends_includes_openai_and_openrouter_alongside_anthropic() {
        let mut cfg = Config::default();
        cfg.llm.provider = "openai".to_string();
        cfg.llm.model = "gpt-4o-mini".to_string();
        cfg.llm.api_key_env = Some("OPENAI_API_KEY".to_string());
        cfg.conversations.compact.extractive_backend = Some(BackendConfig {
            provider: "openrouter".to_string(),
            model: "meta-llama/llama-4".to_string(),
            endpoint: None,
            api_key_env: Some("OPENROUTER_API_KEY".to_string()),
            api_key_ref: None,
            timeout_secs: None,
        });
        let backends = super::super::collect_backend_configs(&cfg);
        let cloud = cloud_backends(&backends);
        assert!(cloud.iter().any(|b| b.provider == "openai"));
        assert!(cloud.iter().any(|b| b.provider == "openrouter"));
    }

    /// reqwest forwards `x-api-key` across hosts, so the probe must not
    /// follow a redirect (#3096).
    #[tokio::test]
    async fn anthropic_probe_does_not_send_the_key_to_a_redirect_target() {
        let dest = MockServer::start().await;
        let origin = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models/claude-a"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/moved", dest.uri())),
            )
            .mount(&origin)
            .await;
        let resp = get_anthropic_model(&origin.uri(), "claude-a", "test-key")
            .await
            .unwrap();
        let leaked = dest.received_requests().await.unwrap();
        assert!(leaked.is_empty(), "the second host saw {leaked:?}");
        assert_eq!(resp.status(), 302, "the redirect must be reported");
        let line = anthropic_failure_line("claude-a", &origin.uri(), &resp);
        assert!(
            line.contains(&format!("{}/moved", dest.uri())),
            "the line must name the target: {line}"
        );
    }

    /// `OpenAIBackend` follows no redirects, so a probe that did would report
    /// an endpoint healthy that every real call then fails on.
    #[tokio::test]
    async fn openai_probe_reports_a_redirect_instead_of_following_it() {
        let dest = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"data":[{"id":"m"}]}"#))
            .mount(&dest)
            .await;
        let origin = MockServer::start().await;
        let target = format!("{}/v1/models", dest.uri());
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(307).insert_header("location", target.as_str()))
            .mount(&origin)
            .await;

        let endpoint = format!("{}/v1", origin.uri());
        let outcome =
            probe_openai_compatible(&endpoint, "m", Some("test-key"), Duration::from_secs(2)).await;

        let OpenAiCompatProbe::Redirected { status, detail } = outcome else {
            panic!("expected Redirected, got {outcome:?}");
        };
        assert_eq!(status, reqwest::StatusCode::TEMPORARY_REDIRECT);
        assert!(detail.contains(&target), "must name the target: {detail}");
        assert!(dest.received_requests().await.unwrap().is_empty());
    }

    /// `OpenAIBackend` refuses same-origin redirects too.
    #[tokio::test]
    async fn openai_probe_reports_a_same_origin_redirect() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(308).insert_header("location", "/v2/models"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/models"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"data":[{"id":"m"}]}"#))
            .mount(&server)
            .await;

        let endpoint = format!("{}/v1", server.uri());
        let outcome = probe_openai_compatible(&endpoint, "m", None, Duration::from_secs(2)).await;

        let OpenAiCompatProbe::Redirected { status, detail } = outcome else {
            panic!("expected Redirected, got {outcome:?}");
        };
        assert_eq!(status, reqwest::StatusCode::PERMANENT_REDIRECT);
        let target = format!("{}/v2/models", server.uri());
        assert!(detail.contains(&target), "must name the target: {detail}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn openai_probe_reports_a_redirect_without_a_target_as_bad_status() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(307))
            .mount(&server)
            .await;

        let outcome =
            probe_openai_compatible(&server.uri(), "m", None, Duration::from_secs(2)).await;

        assert!(
            matches!(
                outcome,
                OpenAiCompatProbe::BadStatus(reqwest::StatusCode::TEMPORARY_REDIRECT)
            ),
            "got: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn probe_openai_compatible_reports_model_present() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(
                    r#"{"data":[{"id":"Qwen3.5-4B-MLX-4bit"},{"id":"other-model"}]}"#,
                ),
            )
            .mount(&server)
            .await;

        let endpoint = format!("{}/v1", server.uri());
        let outcome = probe_openai_compatible(
            &endpoint,
            "Qwen3.5-4B-MLX-4bit",
            None,
            Duration::from_secs(2),
        )
        .await;

        match outcome {
            OpenAiCompatProbe::Listed {
                model_found,
                total_models,
            } => {
                assert!(model_found, "configured model must be reported present");
                assert_eq!(total_models, 2);
            }
            other => panic!("expected Listed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn probe_openai_compatible_reports_model_missing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"data":[{"id":"some-other-model"}]}"#),
            )
            .mount(&server)
            .await;

        let endpoint = format!("{}/v1", server.uri());
        let outcome =
            probe_openai_compatible(&endpoint, "not-there", None, Duration::from_secs(2)).await;

        match outcome {
            OpenAiCompatProbe::Listed {
                model_found,
                total_models,
            } => {
                assert!(!model_found, "an unlisted model must be reported missing");
                assert_eq!(total_models, 1);
            }
            other => panic!("expected Listed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn probe_openai_compatible_reports_bad_status() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let endpoint = format!("{}/v1", server.uri());
        let outcome =
            probe_openai_compatible(&endpoint, "whatever", None, Duration::from_secs(2)).await;

        match outcome {
            OpenAiCompatProbe::BadStatus(status) => assert_eq!(status.as_u16(), 401),
            other => panic!("expected BadStatus, got {other:?}"),
        }
    }
}
