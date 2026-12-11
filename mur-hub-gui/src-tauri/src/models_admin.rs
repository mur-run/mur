//! Tauri commands backing the Model Library surface. Thin wrappers over
//! `mur_core::model_discovery` + `mur_core::model_prices`, writing the
//! shared `~/.mur/models.yaml` registry. Secrets are stored as SecretRef
//! and never returned to the UI.

use mur_common::model::{ModelEntry, ModelRegistry};
use mur_common::route::RouteTier;
use mur_common::secret::SecretRef;
use mur_core::model_discovery::{self, default_alias, wire_protocol_for};
use mur_core::model_prices::{self, PriceInfo};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

const PROBE_TIMEOUT_SECS: u64 = 3;
const DISCOVER_TIMEOUT_SECS: u64 = 10;
/// Keychain service name for stored provider keys.
const KEYCHAIN_SERVICE: &str = "mur";

#[derive(Serialize)]
pub struct EnrichedModelView {
    pub model: String,
    pub alias: String,
    pub input_cost: Option<f64>,
    pub output_cost: Option<f64>,
    pub context_window: Option<u64>,
}

impl EnrichedModelView {
    pub fn build(provider: &str, model: &str, price: Option<PriceInfo>) -> Self {
        Self {
            alias: default_alias(provider, model),
            input_cost: price.as_ref().map(|p| p.input_per_1k),
            output_cost: price.as_ref().map(|p| p.output_per_1k),
            context_window: price.as_ref().and_then(|p| p.context_window),
            model: model.to_string(),
        }
    }
}

#[derive(Serialize)]
pub struct DetectedLocalView {
    pub key: String,
    pub name: String,
    pub base_url: String,
    pub models: Vec<EnrichedModelView>,
}

/// A secret ready to persist: the reference written to `models.yaml`, plus
/// the key to put in the Keychain first (keychain kind only).
pub struct SecretPlan {
    pub secret: SecretRef,
    pub keychain_value: Option<String>,
}

/// Build a SecretRef from a UI kind + value. Empty value → None.
///
/// For `env` / `file` the value *is* the reference (`OPENAI_API_KEY`,
/// `file:/path`). For `keychain` the value is the key itself: it must be
/// stored under `KEYCHAIN_SERVICE/<account>` and only that name written to
/// the registry — never the key (that was the bug that put
/// `keychain:mur/sk-…` into models.yaml).
pub fn build_secret(kind: &str, value: &str, account: &str) -> Option<SecretPlan> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    match kind {
        "env" => {
            let name = value.strip_prefix("env:").unwrap_or(value);
            is_env_var_name(name).then(|| SecretPlan {
                secret: SecretRef::Env(name.to_string()),
                keychain_value: None,
            })
        }
        "file" => {
            let path = value.strip_prefix("file:").unwrap_or(value);
            (!path.is_empty()).then(|| SecretPlan {
                secret: SecretRef::File(std::path::PathBuf::from(path)),
                keychain_value: None,
            })
        }
        _ => Some(SecretPlan {
            secret: SecretRef::Keychain {
                service: KEYCHAIN_SERVICE.to_string(),
                account: account.to_string(),
            },
            keychain_value: Some(value.to_string()),
        }),
    }
}

/// `[A-Za-z_][A-Za-z0-9_]*` — a real variable name. Rejects a pasted key
/// (`sk-…` has a dash), so it can never be written to models.yaml as `env:sk-…`.
fn is_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Validate a UI kind + value without touching the Keychain. `None` value
/// is fine (no secret); a non-empty value that is not a valid reference
/// for its kind is an error the UI can show next to the field.
fn plan_secret(
    kind: &str,
    value: Option<&str>,
    account: &str,
) -> Result<Option<SecretPlan>, String> {
    let value = value.unwrap_or("").trim();
    if value.is_empty() {
        return Ok(None);
    }
    build_secret(kind, value, account)
        .map(Some)
        .ok_or_else(|| match kind {
            "env" => "env mode expects a variable name like DEEPSEEK_API_KEY, not the key itself"
                .to_string(),
            "file" => "file mode expects a path to a file holding the key".to_string(),
            _ => "invalid secret".to_string(),
        })
}

fn mur_home() -> std::path::PathBuf {
    ModelRegistry::default_path()
        .ok()
        .and_then(|p| p.parent().map(|x| x.to_path_buf()))
        .unwrap_or_default()
}

#[derive(Deserialize)]
pub struct Pick {
    pub model: String,
    pub alias: String,
}

#[tauri::command]
pub fn probe_local_providers() -> Result<Vec<DetectedLocalView>, String> {
    let home = mur_home();
    let detected = model_discovery::probe_local(PROBE_TIMEOUT_SECS);
    Ok(detected
        .into_iter()
        .map(|d| DetectedLocalView {
            models: d
                .models
                .iter()
                .map(|m| {
                    let price = model_prices::lookup(&home, &d.key, m, true);
                    EnrichedModelView::build(&d.key, m, price)
                })
                .collect(),
            key: d.key,
            name: d.name,
            base_url: d.base_url,
        })
        .collect())
}

/// Find the stored `SecretRef` to reuse when re-exploring an already-connected
/// provider: the first entry belonging to `vendor` that carries a secret.
///
/// Matched on vendor candidates, not `provider`: the Library's rail is keyed
/// by vendor, while the entry records the protocol it is dialed with.
/// Returns `None` for providers with no stored credential (e.g. local).
pub fn provider_secret_ref(reg: &ModelRegistry, vendor: &str) -> Option<SecretRef> {
    reg.models
        .values()
        .find(|e| e.secret.is_some() && e.vendor_candidates().iter().any(|v| v == vendor))
        .and_then(|e| e.secret.clone())
}

/// Base URL already stored for `vendor`, if any.
///
/// Matched against the entry's vendor candidates, not its `provider` field:
/// after a DeepSeek entry is written as `provider: openai`, only the recorded
/// vendor (or its endpoint host) still identifies it as DeepSeek.
///
/// A provider fronted by a proxy (mur-model-gateway, LiteLLM, a self-hosted
/// relay) has its endpoint in the registry, not at the vendor's canonical
/// host. Discovery must reuse it or it dials the vendor directly with a
/// gateway token and gets a 401.
pub fn provider_base_url(reg: &ModelRegistry, vendor: &str) -> Option<String> {
    reg.models
        .values()
        .find(|e| e.base_url.is_some() && e.vendor_candidates().iter().any(|v| v == vendor))
        .and_then(|e| e.base_url.clone())
}

/// Endpoint the Model Library should offer for `provider` before the user
/// edits it: an existing registry entry wins, else the local OAuth bridge
/// (mur-model-gateway / cc-proxy) when it is enabled and listening.
///
/// The bridge is Anthropic-specific — it swaps `x-api-key` for the Bearer +
/// betas shape subscription tokens need — so it is only suggested there. A
/// machine with no registry entry and no bridge gets `None`, and the caller
/// keeps the vendor's canonical host (the plain API-key path).
pub fn suggest_base_url(provider: &str) -> Option<String> {
    if let Some(url) = ModelRegistry::default_path()
        .ok()
        .and_then(|p| ModelRegistry::load_from(&p).ok())
        .and_then(|reg| provider_base_url(&reg, provider))
    {
        return Some(url);
    }
    if !provider.eq_ignore_ascii_case("anthropic") {
        return None;
    }
    let cfg = mur_common::config::Config::load_or_default(&mur_home().join("config.yaml"));
    mur_gui_core::oauth_bridge::resolve_bridge_url(
        &cfg.cc_proxy,
        std::env::var("ANTHROPIC_BASE_URL").ok().as_deref(),
        mur_gui_core::oauth_bridge::bridge_is_listening,
    )
}

/// Prefill for the Model Library's BASE URL field. See [`suggest_base_url`].
#[tauri::command]
pub fn suggested_base_url(provider: String) -> Option<String> {
    suggest_base_url(&provider)
}

/// A subscription token sent as `x-api-key` to the vendor host always 401s —
/// it has to traverse the bridge. Say that instead of echoing the raw body.
fn explain_oauth_misroute(key: Option<&str>, base: &str, bridge_url: &str) -> Option<String> {
    let key = key?;
    if !key.contains("sk-ant-oat") || !base.contains("api.anthropic.com") {
        return None;
    }
    Some(format!(
        "This looks like an Anthropic subscription token (sk-ant-oat…), which \
         api.anthropic.com rejects when sent directly. Either point BASE URL at \
         your mur-model-gateway ({bridge_url}), or paste a standard API key \
         (sk-ant-api…) to call Anthropic directly."
    ))
}

#[tauri::command]
pub async fn test_provider(
    provider: String,
    base_url: Option<String>,
    api_key: Option<String>,
    secret_kind: Option<String>,
) -> Result<Vec<EnrichedModelView>, String> {
    let path = ModelRegistry::default_path().map_err(|e| e.to_string())?;
    let reg = ModelRegistry::load_from(&path).ok();

    // In env/file mode the field holds a reference, not the key: resolve it
    // instead of sending `DEEPSEEK_API_KEY` as a bearer token.
    let api_key = match secret_kind.as_deref() {
        Some(kind @ ("env" | "file")) => match plan_secret(kind, api_key.as_deref(), &provider)? {
            Some(plan) => Some(
                plan.secret
                    .resolve_to_string()
                    .await
                    .ok_or_else(|| format!("could not read the key from {}", plan.secret))?,
            ),
            None => None,
        },
        _ => api_key,
    };

    // Explicit key from the UI wins. Otherwise (re-exploring a connected
    // provider with no key field) resolve the provider's stored SecretRef so
    // re-explore no longer 401s.
    let key: Option<String> = match api_key.filter(|k| !k.is_empty()) {
        Some(k) => Some(k),
        None => match reg
            .as_ref()
            .and_then(|reg| provider_secret_ref(reg, &provider))
        {
            Some(secret) => secret.resolve_to_string().await,
            None => None,
        },
    };

    // Same fallback as add_models: an empty field means "whatever this provider
    // already uses", not "the vendor's canonical host".
    let base = base_url
        .filter(|u| !u.trim().is_empty())
        .or_else(|| suggest_base_url(&provider))
        .ok_or_else(|| format!("no base URL for provider {provider}"))?;

    if let Some(msg) = explain_oauth_misroute(
        key.as_deref(),
        &base,
        &mur_common::config::Config::load_or_default(&mur_home().join("config.yaml"))
            .cc_proxy
            .url,
    ) {
        return Err(msg);
    }

    let home = mur_home();
    let home_for_discovery = home.clone();
    let prov = provider.clone();
    let prov2 = provider.clone();
    // discover_models uses reqwest::blocking — run it off the async runtime.
    let ids = tokio::task::spawn_blocking(move || {
        model_discovery::discover_models_for(
            &prov2,
            &home_for_discovery,
            &base,
            key.as_deref(),
            DISCOVER_TIMEOUT_SECS,
        )
    })
    .await
    .map_err(|e| format!("discovery task failed: {e}"))?
    .map_err(|e| format!("discovery failed: {e}"))?;

    Ok(ids
        .into_iter()
        .map(|m| {
            let price = model_prices::lookup(&home, &prov, &m, false);
            EnrichedModelView::build(&prov, &m, price)
        })
        .collect())
}

/// Resolve what an entry must carry to be dialable: the wire protocol for
/// `provider:` and the endpoint for `base_url:`.
///
/// The UI names a **vendor** (its preset key: `deepseek`, `groq`, `google`,
/// `mlx`, …), but `provider:` selects one of the four clients the runtime
/// ships. Writing the vendor there yields an entry the runtime cannot build,
/// and the agent answers every message with a misconfiguration notice — so
/// the vendor is mapped through [`wire_protocol_for`] here, exactly as
/// `mur model connect` does, and kept only for catalog pricing.
///
/// A vendor that maps onto the OpenAI protocol without an endpoint is
/// rejected rather than written: `provider: openai` with no `base_url` dials
/// api.openai.com, so a DeepSeek key would be sent to OpenAI and fail with an
/// error naming the wrong service.
pub fn resolve_wire_target(
    vendor: &str,
    base_url: Option<String>,
) -> Result<(&'static str, Option<String>), String> {
    let protocol = wire_protocol_for(vendor);
    let base = base_url.filter(|u| !u.trim().is_empty());
    if protocol == "openai" && vendor != "openai" && base.is_none() {
        return Err(format!(
            "{vendor} is reached over the OpenAI protocol, so it needs a base URL —              without one the request would go to api.openai.com"
        ));
    }
    Ok((protocol, base))
}

#[tauri::command]
pub async fn add_models(
    provider: String,
    base_url: Option<String>,
    tier: String,
    secret_kind: String,
    secret_value: Option<String>,
    picks: Vec<Pick>,
) -> Result<(), String> {
    let path = ModelRegistry::default_path().map_err(|e| e.to_string())?;
    let mut reg = ModelRegistry::load_from(&path).map_err(|e| e.to_string())?;
    let home = mur_home();
    let route_tier = if tier == "local" {
        RouteTier::Local
    } else {
        RouteTier::Frontier
    };
    // Account is the vendor, same as `mur model connect`, so CLI and Hub
    // share one Keychain item per provider.
    let secret = match plan_secret(&secret_kind, secret_value.as_deref(), &provider)? {
        Some(SecretPlan {
            secret,
            keychain_value,
        }) => {
            if let (Some(key), SecretRef::Keychain { service, account }) = (keychain_value, &secret)
            {
                mur_common::secret::keychain_set(service, account, &key)
                    .await
                    .map_err(|e| format!("store key in Keychain {service}/{account}: {e}"))?;
            }
            Some(secret)
        }
        None => None,
    };
    let is_local = route_tier == RouteTier::Local;
    // Resolve base_url: use the provided value, or fall back to an existing
    // registry entry for the same provider (handles connected providers whose
    // base_url was already stored), or leave None.
    let resolved_base_url = base_url
        .clone()
        .or_else(|| provider_base_url(&reg, &provider));
    // `provider` from the UI is a vendor; the registry field is a protocol.
    let (wire, resolved_base_url) = resolve_wire_target(&provider, resolved_base_url)?;
    for pick in picks {
        // Pricing still keys off the VENDOR — models.dev files DeepSeek under
        // `deepseek`, and knows nothing about the protocol used to reach it.
        let price = model_prices::lookup(&home, &provider, &pick.model, is_local);
        let entry = ModelEntry {
            provider: wire.to_string(),
            // Keep who makes it; `wire` only says how MUR dials it. Recorded
            // only when it adds information.
            vendor: (provider != wire).then(|| provider.clone()),
            model: pick.model.clone(),
            base_url: resolved_base_url.clone(),
            secret: secret.clone(),
            tier: Some(route_tier),
            input_cost_per_1k: price.as_ref().map(|p| p.input_per_1k),
            output_cost_per_1k: price.as_ref().map(|p| p.output_per_1k),
            context_window: price.as_ref().and_then(|p| p.context_window),
            ..Default::default()
        };
        // Non-destructive: only insert if the alias is new.
        reg.models.entry(pick.alias).or_insert(entry);
    }
    reg.save_to(&path).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn remove_model(ref_name: String) -> Result<(), String> {
    let path = ModelRegistry::default_path().map_err(|e| e.to_string())?;
    let mut reg = ModelRegistry::load_from(&path).map_err(|e| e.to_string())?;
    reg.models.remove(&ref_name);
    reg.save_to(&path).map_err(|e| e.to_string())
}

/// Overwrite the cost-per-1k (USD) of an existing registry entry in place.
/// Split out from the `update_model` command so it's testable without disk I/O.
pub fn apply_cost_update(
    reg: &mut ModelRegistry,
    ref_name: &str,
    input_cost: Option<f64>,
    output_cost: Option<f64>,
) -> Result<(), String> {
    let entry = reg
        .models
        .get_mut(ref_name)
        .ok_or_else(|| format!("model '{ref_name}' not found in registry"))?;
    entry.input_cost_per_1k = input_cost;
    entry.output_cost_per_1k = output_cost;
    Ok(())
}

/// Edit the cost-per-1k (USD) of an existing registry entry. Used by the
/// Model Library / Settings "edit" affordance — discovery already fills
/// these from the models.dev catalog, but operators override stale or
/// missing prices here.
#[tauri::command]
pub fn update_model(
    ref_name: String,
    input_cost: Option<f64>,
    output_cost: Option<f64>,
) -> Result<(), String> {
    let path = ModelRegistry::default_path().map_err(|e| e.to_string())?;
    let mut reg = ModelRegistry::load_from(&path).map_err(|e| e.to_string())?;
    apply_cost_update(&mut reg, &ref_name, input_cost, output_cost)?;
    reg.save_to(&path).map_err(|e| e.to_string())
}

/// The concierge agent's slug, which a registry model change restarts.
const CONCIERGE: &str = "mur";

/// Switch the concierge to a registry model, restarting the sidecar.
#[tauri::command]
pub async fn use_registry_model(app: AppHandle, ref_name: String) -> Result<(), String> {
    // The concierge restarts below; never under an override restart's feet.
    if let Err(e) = app
        .state::<crate::override_restart::jobs::OverrideJobs>()
        .refuse_if_busy(CONCIERGE)
    {
        tracing::warn!("model change refused: {e}");
        return Err(e);
    }
    let home = crate::mur_home_path();
    crate::seed_mur::set_concierge_model_ref(&home, &ref_name).map_err(|e| e.to_string())?;

    let supervisor = app.state::<crate::SupervisorState>();
    supervisor.0.stop(CONCIERGE).await;
    if let Err(e) = supervisor.0.start(CONCIERGE).await {
        tracing::warn!("restart concierge after model change failed: {e}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enriched_view_carries_pricing_and_alias() {
        let v = EnrichedModelView::build(
            "openai",
            "gpt-5.2",
            Some(mur_core::model_prices::PriceInfo {
                input_per_1k: 0.00125,
                output_per_1k: 0.01,
                cache_read_per_1k: None,
                cache_write_per_1k: None,
                context_window: Some(400_000),
            }),
        );
        assert_eq!(v.alias, "openai_gpt_5_2");
        assert_eq!(v.input_cost, Some(0.00125));
        assert_eq!(v.output_cost, Some(0.01));
        assert_eq!(v.context_window, Some(400_000));
    }

    #[test]
    fn vendor_presets_are_written_as_the_protocol_the_runtime_can_dial() {
        // Native: vendor name IS the client name, endpoint optional.
        assert_eq!(
            resolve_wire_target("anthropic", None).unwrap(),
            ("anthropic", None)
        );
        assert_eq!(
            resolve_wire_target("openai", None).unwrap(),
            ("openai", None)
        );
        // Every other Model Library preset is OpenAI-protocol. Writing the
        // vendor here produced entries the runtime refuses to build a client
        // for, so the agent replied with a misconfiguration notice instead of
        // answering.
        for vendor in ["deepseek", "groq", "mistral", "xai", "openrouter", "google"] {
            let (protocol, base) =
                resolve_wire_target(vendor, Some(format!("https://api.{vendor}.test/v1"))).unwrap();
            assert_eq!(protocol, "openai", "vendor {vendor}");
            assert!(base.is_some(), "vendor {vendor} must keep its endpoint");
        }
        // Local runtimes: only Ollama has its own client.
        assert_eq!(
            resolve_wire_target("ollama", Some("http://localhost:11434/v1".into()))
                .unwrap()
                .0,
            "ollama"
        );
        assert_eq!(
            resolve_wire_target("mlx", Some("http://127.0.0.1:8000/v1".into()))
                .unwrap()
                .0,
            "openai"
        );
    }

    #[test]
    fn openai_protocol_vendor_without_an_endpoint_is_refused() {
        // Would otherwise send a DeepSeek key to api.openai.com.
        let err = resolve_wire_target("deepseek", None).unwrap_err();
        assert!(err.contains("base URL"), "{err}");
        // Blank counts as absent.
        assert!(resolve_wire_target("groq", Some("   ".into())).is_err());
    }

    #[test]
    fn stored_credential_and_endpoint_are_found_by_vendor_not_protocol() {
        // A DeepSeek entry written the correct way: dialed as openai, but the
        // Library's rail is keyed by vendor, so both lookups must match on it.
        let mut reg = ModelRegistry::default();
        reg.models.insert(
            "deepseek_chat".into(),
            ModelEntry {
                provider: "openai".into(),
                vendor: Some("deepseek".into()),
                model: "deepseek-chat".into(),
                base_url: Some("https://api.deepseek.com/v1".into()),
                secret: Some(SecretRef::Env("DEEPSEEK_KEY".into())),
                ..Default::default()
            },
        );
        assert_eq!(
            provider_base_url(&reg, "deepseek").as_deref(),
            Some("https://api.deepseek.com/v1")
        );
        assert!(provider_secret_ref(&reg, "deepseek").is_some());
        // And not attributed to OpenAI just because that is the protocol.
        assert_eq!(provider_base_url(&reg, "anthropic"), None);
    }

    #[test]
    fn secret_ref_built_from_kind() {
        let env = build_secret("env", "OPENAI_API_KEY", "openai").unwrap();
        assert!(matches!(env.secret, SecretRef::Env(ref v) if v == "OPENAI_API_KEY"));
        assert!(env.keychain_value.is_none());
        assert!(build_secret("keychain", "", "deepseek").is_none()); // empty → no secret
        assert!(build_secret("keychain", "  ", "deepseek").is_none());
    }

    #[test]
    fn env_mode_takes_a_variable_name_never_a_key() {
        let p = build_secret("env", "env:DEEPSEEK_API_KEY", "deepseek").unwrap();
        assert!(matches!(p.secret, SecretRef::Env(ref v) if v == "DEEPSEEK_API_KEY"));
        // A pasted key is rejected, not written as `env:sk-…`.
        assert!(build_secret("env", "sk-9e87deadbeef", "deepseek").is_none());
        assert!(plan_secret("env", Some("sk-9e87deadbeef"), "deepseek").is_err());
        assert!(plan_secret("env", None, "deepseek").unwrap().is_none());
    }

    #[test]
    fn file_mode_accepts_bare_or_prefixed_path() {
        for v in ["/k/deepseek", "file:/k/deepseek"] {
            let p = build_secret("file", v, "deepseek").unwrap();
            assert!(
                matches!(p.secret, SecretRef::File(ref f) if f.to_str() == Some("/k/deepseek"))
            );
        }
    }

    #[test]
    fn keychain_secret_never_puts_the_key_in_the_registry() {
        let key = "sk-9e87deadbeef";
        let plan = build_secret("keychain", &format!(" {key}\n"), "deepseek").unwrap();
        match &plan.secret {
            SecretRef::Keychain { service, account } => {
                assert_eq!(service, KEYCHAIN_SERVICE);
                assert_eq!(account, "deepseek");
            }
            other => panic!("expected keychain ref, got {other:?}"),
        }
        // The key goes to the Keychain, trimmed…
        assert_eq!(plan.keychain_value.as_deref(), Some(key));
        // …and never into what models.yaml serialises.
        assert!(!plan.secret.to_string().contains("sk-"));
    }

    #[test]
    fn provider_secret_ref_picks_stored_credential() {
        let mut reg = ModelRegistry::default();
        // anthropic entry with a keychain secret
        reg.models.insert(
            "claude_opus".into(),
            ModelEntry {
                provider: "anthropic".into(),
                model: "claude-opus-4-8".into(),
                secret: Some(SecretRef::Keychain {
                    service: "mur".into(),
                    account: "anthropic".into(),
                }),
                ..Default::default()
            },
        );
        // local entry with no secret
        reg.models.insert(
            "ollama_llama3".into(),
            ModelEntry {
                provider: "ollama".into(),
                model: "llama3".into(),
                tier: Some(RouteTier::Local),
                ..Default::default()
            },
        );

        // connected provider → returns its stored SecretRef
        assert!(matches!(
            provider_secret_ref(&reg, "anthropic"),
            Some(SecretRef::Keychain { .. })
        ));
        // local / keyless provider → None
        assert_eq!(provider_secret_ref(&reg, "ollama"), None);
        // unknown provider → None
        assert_eq!(provider_secret_ref(&reg, "openai"), None);
    }

    #[test]
    fn apply_cost_update_overwrites_existing_entry() {
        let mut reg = ModelRegistry::default();
        reg.models.insert(
            "openai_gpt5".into(),
            ModelEntry {
                provider: "openai".into(),
                model: "gpt-5.2".into(),
                input_cost_per_1k: Some(0.001),
                output_cost_per_1k: Some(0.01),
                ..Default::default()
            },
        );

        apply_cost_update(&mut reg, "openai_gpt5", Some(0.002), None).unwrap();

        let entry = &reg.models["openai_gpt5"];
        assert_eq!(entry.input_cost_per_1k, Some(0.002));
        assert_eq!(entry.output_cost_per_1k, None);
    }

    #[test]
    fn apply_cost_update_errors_on_unknown_ref() {
        let mut reg = ModelRegistry::default();
        assert!(apply_cost_update(&mut reg, "missing", Some(0.001), None).is_err());
    }

    fn reg_with(provider: &str, base_url: Option<&str>) -> ModelRegistry {
        let mut reg = ModelRegistry::default();
        reg.models.insert(
            format!("{provider}_a"),
            ModelEntry {
                provider: provider.into(),
                model: "m".into(),
                base_url: base_url.map(str::to_string),
                ..Default::default()
            },
        );
        reg
    }

    #[test]
    fn provider_base_url_returns_the_gateway_endpoint_in_use() {
        let reg = reg_with("anthropic", Some("http://127.0.0.1:8088"));
        assert_eq!(
            provider_base_url(&reg, "anthropic").as_deref(),
            Some("http://127.0.0.1:8088")
        );
        // Untouched providers must not inherit it.
        assert_eq!(provider_base_url(&reg, "openai"), None);
    }

    #[test]
    fn provider_base_url_skips_entries_without_one() {
        let mut reg = reg_with("anthropic", None);
        reg.models.insert(
            "anthropic_b".into(),
            ModelEntry {
                provider: "anthropic".into(),
                model: "m2".into(),
                base_url: Some("http://127.0.0.1:8088".into()),
                ..Default::default()
            },
        );
        assert_eq!(
            provider_base_url(&reg, "anthropic").as_deref(),
            Some("http://127.0.0.1:8088")
        );
    }

    const BRIDGE: &str = "http://127.0.0.1:8088";

    #[test]
    fn oauth_token_against_the_vendor_host_is_explained_not_echoed() {
        let msg = explain_oauth_misroute(
            Some("sk-ant-oat03-EXAMPLE"),
            "https://api.anthropic.com/v1",
            BRIDGE,
        );
        assert!(msg.is_some_and(|m| m.contains(BRIDGE)));
    }

    #[test]
    fn oauth_token_through_the_gateway_is_allowed() {
        assert_eq!(
            explain_oauth_misroute(Some("sk-ant-oat03-EXAMPLE"), BRIDGE, BRIDGE),
            None
        );
    }

    #[test]
    fn plain_api_key_against_the_vendor_host_is_allowed() {
        assert_eq!(
            explain_oauth_misroute(
                Some("sk-ant-api03-EXAMPLE"),
                "https://api.anthropic.com/v1",
                BRIDGE
            ),
            None
        );
        assert_eq!(
            explain_oauth_misroute(None, "https://api.anthropic.com/v1", BRIDGE),
            None
        );
    }
}
