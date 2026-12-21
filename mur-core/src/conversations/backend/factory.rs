//! ChatBackend factory. Selects backend from BackendConfig (mur-common
//! schema), wraps real backends in RetryingBackend.
//!
//! See spec §5.4 + §8.1.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use mur_common::config::BackendConfig;

use super::{ChatBackend, mock::MockBackend, ollama::OllamaBackend};

/// Build a backend from BackendConfig. Honors MUR_LLM_MOCK / MUR_OLLAMA_MOCK
/// env vars: when either is set, returns a bare MockBackend (no retry wrapper)
/// for deterministic test timing.
///
/// Real providers (ollama, anthropic) are wrapped in
/// `RetryingBackend::with_default_policy` so all callers inherit retries
/// on `BackendError::{Timeout, ServerError(5xx), RateLimited}`.
///
/// **Backwards-compatible: builds without telemetry.** Used by tests and any
/// caller that doesn't have a stage tag. Production call sites should use
/// `build_for_stage` so per-call cost telemetry is recorded.
#[allow(dead_code)] // used by tests/cli_conversations.rs (separate compilation unit)
pub fn build(cfg: &BackendConfig) -> Result<Arc<dyn ChatBackend>> {
    build_raw(cfg)
}

/// Build a backend wrapped in `TelemetryBackend` so every call writes a
/// JSONL record under `~/.mur/telemetry/llm-calls-<YYYY-MM-DD>.jsonl`.
/// `stage` is the call-site tag (e.g. `"extractive"`, `"ask.generate"`)
/// used by the cost-report aggregator. See plan task 8.
pub fn build_for_stage(cfg: &BackendConfig, stage: &'static str) -> Result<Arc<dyn ChatBackend>> {
    let raw = build_raw(cfg)?;
    // Skip telemetry in test/mock modes — keeps tests from polluting
    // ~/.mur/telemetry/. MUR_TELEMETRY_DISABLE=1 also opts out at runtime.
    if std::env::var("MUR_LLM_MOCK").is_ok()
        || std::env::var("MUR_OLLAMA_MOCK").is_ok()
        || std::env::var("MUR_TELEMETRY_DISABLE").is_ok()
    {
        return Ok(raw);
    }
    Ok(Arc::new(super::telemetry::TelemetryBackend::new(
        raw, stage,
    )))
}

/// Provider default endpoints, used when `BackendConfig.endpoint` is `None`.
/// Module-private: the only accessor outside `build_raw` is `default_endpoint`
/// below — nothing else should reach for these literals directly (conversations
/// backend doctor task, 2026-08-03).
const DEFAULT_ANTHROPIC_ENDPOINT: &str = "https://api.anthropic.com";
const DEFAULT_OPENAI_ENDPOINT: &str = "https://api.openai.com/v1";
const DEFAULT_OPENROUTER_ENDPOINT: &str = "https://openrouter.ai/api/v1";
const DEFAULT_GEMINI_ENDPOINT: &str = "https://generativelanguage.googleapis.com";

/// Default env var name for an API-key-bearing provider. Mirrors the
/// historical mur-common::config::LlmConfig fallback so users with
/// `provider: anthropic` and no explicit `api_key_env:` keep working
/// after P4 migrates them onto BackendConfig.
fn default_key_env(provider: &str) -> &'static str {
    match provider {
        "anthropic" => "ANTHROPIC_API_KEY",
        "openai" => "OPENAI_API_KEY",
        "gemini" => "GEMINI_API_KEY",
        "openrouter" => "OPENROUTER_API_KEY",
        _ => "LLM_API_KEY",
    }
}

/// Single source of truth for "what endpoint does provider X dial when
/// `BackendConfig.endpoint` is `None`" — called by both `build_raw` (the
/// real dial-out path, below) and `cmd::conversations_cmd::backends`'s
/// doctor listing (`pub(crate)` for that cross-module call).
///
/// Before this fix, `backends.rs` kept its own copy of this same
/// provider-match to render a fallback endpoint for doctor's per-stage
/// table. Extracting the four `DEFAULT_*_ENDPOINT` constants fixed drift
/// in the *values*, but the two match arms themselves could still drift:
/// adding a provider here without also adding it to the other copy would
/// have doctor silently print `(no default endpoint for X)` for a
/// provider that dials just fine. Routing both call sites through this
/// one function makes that class of bug structurally impossible — there
/// is exactly one place in the crate that answers this question.
pub(crate) fn default_endpoint(provider: &str) -> Option<&'static str> {
    match provider {
        "ollama" => Some(mur_common::config::DEFAULT_OLLAMA_ENDPOINT),
        "anthropic" => Some(DEFAULT_ANTHROPIC_ENDPOINT),
        "openai" => Some(DEFAULT_OPENAI_ENDPOINT),
        "openrouter" => Some(DEFAULT_OPENROUTER_ENDPOINT),
        "gemini" => Some(DEFAULT_GEMINI_ENDPOINT),
        _ => None,
    }
}

/// `pub(crate)` so `cmd::conversations_cmd::backends` can reuse the same
/// SecretRef/env-var resolution `doctor` needs for its cloud-provider key
/// checks, instead of re-implementing it (conversations backend doctor task,
/// 2026-08-03).
pub(crate) fn resolve_api_key(cfg: &BackendConfig) -> Result<String> {
    if let Some(r) = cfg.api_key_ref.as_deref() {
        let sref: mur_common::secret::SecretRef = r
            .parse()
            .map_err(|e| anyhow::anyhow!("{} backend api_key_ref invalid: {e}", cfg.provider))?;
        return sref.resolve_to_string_blocking().ok_or_else(|| {
            anyhow::anyhow!(
                "{} backend api_key_ref {r} did not resolve (and no usable api_key_env fallback was attempted — fix or remove api_key_ref)",
                cfg.provider
            )
        });
    }
    let env_var = cfg
        .api_key_env
        .as_deref()
        .unwrap_or_else(|| default_key_env(&cfg.provider));
    std::env::var(env_var).map_err(|_| {
        anyhow::anyhow!(
            "{} backend env var {env_var} is not set or not readable",
            cfg.provider
        )
    })
}

/// The key for a `provider: openai` entry, or `None` to send no credential.
///
/// `provider: openai` names the wire protocol, not the vendor: `mur model
/// connect` and the Hub write it for a local runtime (oMLX, LM Studio, vLLM)
/// that does not authenticate, and such an entry carries no secret. Before
/// this, it fell through to `OPENAI_API_KEY` and failed on a credential the
/// server ignores — the shadow reviewer's local model never ran.
///
/// Deliberately narrow, so nothing that dialled before changes:
/// - an explicit `api_key_env` / `api_key_ref` is still required to resolve;
/// - a readable `OPENAI_API_KEY` is still sent, loopback or not — a loopback
///   `mur-model-gateway` route may rely on it being forwarded;
/// - only "no secret named, default env var unset, endpoint on this machine"
///   goes keyless, where the old code could only error. No placeholder token
///   is sent: the gateway reads any client credential as "authenticates
///   itself" and would stop attaching its own login.
fn openai_api_key(cfg: &BackendConfig) -> Result<Option<String>> {
    match resolve_api_key(cfg) {
        Ok(key) => Ok(Some(key)),
        // Only an *unset* default var: a set-but-unreadable one is a broken
        // setup to report, not a reason to drop the credential.
        Err(_)
            if cfg.api_key_env.is_none()
                && cfg.api_key_ref.is_none()
                && matches!(
                    std::env::var(default_key_env(&cfg.provider)),
                    Err(std::env::VarError::NotPresent)
                )
                && cfg
                    .endpoint
                    .as_deref()
                    .is_some_and(mur_agent_runtime::llm::loopback::is_loopback_base_url) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn build_raw(cfg: &BackendConfig) -> Result<Arc<dyn ChatBackend>> {
    if std::env::var("MUR_LLM_MOCK").is_ok() || std::env::var("MUR_OLLAMA_MOCK").is_ok() {
        tracing::debug!(provider = %cfg.provider, "MUR_LLM_MOCK active — using MockBackend");
        return Ok(Arc::new(MockBackend::new()));
    }
    let inner: Arc<dyn ChatBackend> = match cfg.provider.as_str() {
        "ollama" => {
            let endpoint = cfg.endpoint.as_deref().unwrap_or_else(|| {
                default_endpoint("ollama").expect("ollama has a default endpoint")
            });
            let timeout = Duration::from_secs(cfg.timeout_secs.unwrap_or(120));
            Arc::new(OllamaBackend::new(endpoint, timeout))
        }
        "anthropic" => {
            let api_key = resolve_api_key(cfg)?;
            let endpoint = cfg.endpoint.as_deref().unwrap_or_else(|| {
                default_endpoint("anthropic").expect("anthropic has a default endpoint")
            });
            let timeout = Duration::from_secs(cfg.timeout_secs.unwrap_or(120));
            Arc::new(super::anthropic::AnthropicBackend::new(
                endpoint, &api_key, timeout,
            ))
        }
        "openai" => {
            let endpoint = cfg.endpoint.as_deref().unwrap_or_else(|| {
                default_endpoint("openai").expect("openai has a default endpoint")
            });
            let timeout = Duration::from_secs(cfg.timeout_secs.unwrap_or(120));
            match openai_api_key(cfg)? {
                Some(api_key) => Arc::new(super::openai::OpenAIBackend::new(
                    endpoint, &api_key, timeout,
                )),
                None => Arc::new(super::openai::OpenAIBackend::authless(endpoint, timeout)),
            }
        }
        "openrouter" => {
            let api_key = resolve_api_key(cfg)?;
            let endpoint = cfg.endpoint.as_deref().unwrap_or_else(|| {
                default_endpoint("openrouter").expect("openrouter has a default endpoint")
            });
            let timeout = Duration::from_secs(cfg.timeout_secs.unwrap_or(120));
            Arc::new(super::openai::OpenAIBackend::new(
                endpoint, &api_key, timeout,
            ))
        }
        "gemini" => {
            let api_key = resolve_api_key(cfg)?;
            let endpoint = cfg.endpoint.as_deref().unwrap_or_else(|| {
                default_endpoint("gemini").expect("gemini has a default endpoint")
            });
            let timeout = Duration::from_secs(cfg.timeout_secs.unwrap_or(120));
            Arc::new(super::gemini::GeminiBackend::new(
                endpoint, &api_key, timeout,
            ))
        }
        "claude" => {
            // Claude subscription via the loopback `mur-model-gateway`, which
            // holds the Claude Code login. Mirrors the runtime's
            // `ClaudeClient::from_entry` (#2679): a secret is refused rather
            // than ignored, and only a loopback `/v1` base_url is dialled —
            // the same edit on `provider: anthropic` would land on API billing.
            if cfg.api_key_env.is_some() || cfg.api_key_ref.is_some() {
                bail!(
                    "claude entries take no secret: the loopback gateway holds the Claude Code login"
                );
            }
            let base = cfg.endpoint.as_deref().ok_or_else(|| {
                anyhow::anyhow!("claude entry needs base_url (http://127.0.0.1:<port>/v1)")
            })?;
            let url = mur_agent_runtime::llm::loopback::validate_loopback_base_url(
                base,
                mur_agent_runtime::llm::claude::CLAUDE_ROUTE_PATH,
            )?;
            // AnthropicBackend appends `/v1/messages`; hand it the origin.
            let origin = &url[..url::Position::BeforePath];
            let timeout = Duration::from_secs(cfg.timeout_secs.unwrap_or(120));
            Arc::new(super::anthropic::AnthropicBackend::authless(
                origin, timeout,
            ))
        }
        other => bail!("unsupported provider: {other}"),
    };
    Ok(Arc::new(
        super::retry::RetryingBackend::with_default_policy(inner),
    ))
}

#[cfg(test)]
mod claude_tests;

#[cfg(test)]
mod openai_local_tests;

#[cfg(test)]
mod tests;
