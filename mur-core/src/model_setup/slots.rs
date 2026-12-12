//! Model-slot get/set for the Hub Settings one-pager and the wizard.
//!
//! A "slot" is one of the eight model-consuming stages. `smart` (chat/answer
//! model, `llm.*`) and `search` (embeddings) are the two primary slots users
//! pick directly; `ask`/`compact`/`rollup` conversation stages default to
//! following `smart` and can be pinned independently via a per-stage backend
//! override; `summarize`/`reflector`/`curator` are secondary slots.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::store::config::{load_config, save_config};
use mur_common::config::{BackendConfig, Config};
use mur_common::model::{ModelRegistry, RoleEntry};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotId {
    Smart,
    Search,
    Ask,
    Compact,
    Rollup,
    Summarize,
    Reflector,
    Curator,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SlotSelection {
    /// Pick a registry model by ref name — secret ref comes from the entry.
    Registry { ref_name: String },
    /// Pick a detected local model.
    Local {
        provider: String,
        model: String,
        base_url: String,
        dims: Option<usize>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlotView {
    pub provider: String,
    pub model: String,
    pub api_key_ref: Option<String>,
    /// "ready" | "key_missing" | "unset"
    pub health: String,
    /// True when this sub-slot mirrors the smart slot (value equality).
    pub follows_smart: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSlotsView {
    pub smart: SlotView,
    pub search: SlotView,
    pub ask: SlotView,
    pub compact: SlotView,
    pub rollup: SlotView,
    pub summarize: Option<String>,
    pub reflector: Option<String>,
    pub curator: Option<String>,
}

fn ask_pair(cfg: &Config) -> (String, String) {
    let b = cfg.conversations.ask.effective_backend(&cfg.llm);
    (b.provider, b.model)
}

fn compact_pair(cfg: &Config) -> (String, String) {
    let b = cfg
        .conversations
        .compact
        .effective_extractive_backend(&cfg.llm);
    (b.provider, b.model)
}

fn rollup_pair(cfg: &Config) -> (String, String) {
    let b = cfg
        .conversations
        .rollup
        .effective_extractive_backend(&cfg.llm);
    (b.provider, b.model)
}

fn health_for(provider: &str, api_key_ref: Option<&str>) -> String {
    if provider == "ollama" {
        return "ready".into();
    }
    // ponytail: this is the only place the lib's test binary can reach the
    // real login keychain. `MUR_HOME` is mutated by ~45 unsynchronized
    // set/remove pairs across this crate's tests behind 5 different mutexes;
    // losing that race makes `get_slots()` read the developer's actual
    // ~/.mur/config.yaml and pops a macOS password prompt per keychain: ref.
    // Compiles to `false` in release. Upgrade path: one crate-wide env lock.
    if cfg!(test) {
        return "unset".into();
    }
    match api_key_ref {
        None => "unset".into(),
        Some(r) => match r.parse::<mur_common::secret::SecretRef>() {
            Ok(s) => match s.resolve_blocking() {
                Ok(_) => "ready".into(),
                Err(_) => "key_missing".into(),
            },
            Err(_) => "key_missing".into(),
        },
    }
}

fn slot_view(
    provider: String,
    model: String,
    api_key_ref: Option<String>,
    smart: &(String, String),
) -> SlotView {
    let health = health_for(&provider, api_key_ref.as_deref());
    let follows_smart = (&provider, &model) == (&smart.0, &smart.1);
    SlotView {
        provider,
        model,
        api_key_ref,
        health,
        follows_smart,
    }
}

pub fn get_slots() -> Result<ModelSlotsView> {
    let cfg = load_config()?;
    let smart_pair = (cfg.llm.provider.clone(), cfg.llm.model.clone());

    let smart = slot_view(
        cfg.llm.provider.clone(),
        cfg.llm.model.clone(),
        cfg.llm.api_key_ref.clone(),
        &smart_pair,
    );
    let search = slot_view(
        cfg.embedding.provider.clone(),
        cfg.embedding.model.clone(),
        cfg.embedding.api_key_ref.clone(),
        &smart_pair,
    );
    let (ap, am) = ask_pair(&cfg);
    let ask = slot_view(
        ap,
        am,
        cfg.conversations
            .ask
            .backend
            .as_ref()
            .and_then(|b| b.api_key_ref.clone()),
        &smart_pair,
    );
    let (cp, cm) = compact_pair(&cfg);
    let compact = slot_view(
        cp,
        cm,
        cfg.conversations
            .compact
            .extractive_backend
            .as_ref()
            .and_then(|b| b.api_key_ref.clone()),
        &smart_pair,
    );
    let (rp, rm) = rollup_pair(&cfg);
    let rollup = slot_view(rp, rm, None, &smart_pair);

    let reg = ModelRegistry::load_from(&ModelRegistry::default_path()?).unwrap_or_default();

    Ok(ModelSlotsView {
        smart,
        search,
        ask,
        compact,
        rollup,
        summarize: cfg.conversations.ask.summarize_model.clone(),
        reflector: reg.roles.get("reflector").map(|r| r.primary.clone()),
        curator: reg.roles.get("curator").map(|r| r.primary.clone()),
    })
}

/// A selection resolved down to a concrete (provider, model, endpoint, api_key_ref).
struct Resolved {
    provider: String,
    model: String,
    endpoint: Option<String>,
    api_key_ref: Option<String>,
}

fn resolve_selection(sel: &SlotSelection, reg: &ModelRegistry) -> Result<Resolved> {
    match sel {
        SlotSelection::Registry { ref_name } => {
            let entry = reg
                .models
                .get(ref_name)
                .ok_or_else(|| anyhow::anyhow!("no such model in registry: {ref_name}"))?;
            Ok(Resolved {
                provider: entry.provider.clone(),
                model: entry.model.clone(),
                endpoint: entry.base_url.clone(),
                api_key_ref: entry.secret.as_ref().map(|s| s.to_string()),
            })
        }
        SlotSelection::Local {
            provider,
            model,
            base_url,
            ..
        } => Ok(Resolved {
            provider: provider.clone(),
            model: model.clone(),
            endpoint: Some(base_url.clone()),
            api_key_ref: None,
        }),
    }
}

/// Pins a resolved selection as an explicit per-stage backend override for
/// Ask/Compact/Rollup. Local and Registry now produce the same shape once
/// resolved (`Resolved`), so both always pin. Compact/Rollup each pin BOTH
/// the extractive and abstractive halves to the same resolved backend — a
/// stage without an override inherits the smart slot (`cfg.llm`), which can
/// be cloud, so leaving one half unset would silently split the stage
/// across two different backends (I2).
fn write_conversation_stage(cfg: &mut Config, id: SlotId, r: &Resolved) -> Result<()> {
    let backend = BackendConfig {
        provider: r.provider.clone(),
        model: r.model.clone(),
        endpoint: r.endpoint.clone(),
        api_key_env: None,
        api_key_ref: r.api_key_ref.clone(),
        timeout_secs: None,
    };
    match id {
        SlotId::Ask => cfg.conversations.ask.backend = Some(backend),
        SlotId::Compact => {
            cfg.conversations.compact.extractive_backend = Some(backend.clone());
            cfg.conversations.compact.abstractive_backend = Some(backend);
        }
        SlotId::Rollup => {
            cfg.conversations.rollup.extractive_backend = Some(backend.clone());
            cfg.conversations.rollup.abstractive_backend = Some(backend);
        }
        _ => unreachable!("write_conversation_stage only called for Ask/Compact/Rollup"),
    }
    Ok(())
}

fn write_role(role: &str, sel: &SlotSelection) -> Result<()> {
    let SlotSelection::Registry { ref_name } = sel else {
        bail!("this stage picks a registry model; pick a registry entry")
    };
    let path = ModelRegistry::default_path()?;
    let guard = ModelRegistry::lock(&path)?;
    let mut reg = guard.load()?;
    reg.roles.insert(
        role.to_string(),
        RoleEntry {
            primary: ref_name.clone(),
            fallback: None,
            cost_budget_per_day_usd: None,
            privacy_local_only: false,
            route_policy: None,
        },
    );
    reg.save_to(&path)
}

pub fn set_slot(slot: SlotId, sel: &SlotSelection) -> Result<ModelSlotsView> {
    match slot {
        SlotId::Reflector => {
            write_role("reflector", sel)?;
            return get_slots();
        }
        SlotId::Curator => {
            write_role("curator", sel)?;
            return get_slots();
        }
        _ => {}
    }

    let path = ModelRegistry::default_path()?;
    let reg = ModelRegistry::load_from(&path)?;
    let mut cfg = load_config()?;

    match slot {
        SlotId::Smart => {
            let old_pair = (cfg.llm.provider.clone(), cfg.llm.model.clone());
            let ask_follows = ask_pair(&cfg) == old_pair;
            let compact_follows = compact_pair(&cfg) == old_pair;
            let rollup_follows = rollup_pair(&cfg) == old_pair;

            let r = resolve_selection(sel, &reg)?;
            cfg.llm.provider = r.provider;
            cfg.llm.model = r.model;
            cfg.llm.openai_url = r.endpoint;
            cfg.llm.api_key_ref = r.api_key_ref;

            // A stage that was already tracking `smart` keeps tracking it —
            // clear its override back to `None` so it goes on *inheriting*
            // through `effective_backend`/`effective_extractive_backend`,
            // per those fields' own "`None` = inherit the smart slot" doc
            // comment. Re-pinning an explicit resolved copy here instead
            // would look the same today but would (a) go stale the moment
            // `cfg.llm` changes through any path other than this one — e.g.
            // a bare API-key-ref rotation — and (b) leave the `None`-inherit
            // mechanism dead on the one call path it was built for.
            if ask_follows {
                cfg.conversations.ask.backend = None;
            }
            if compact_follows {
                cfg.conversations.compact.extractive_backend = None;
                cfg.conversations.compact.abstractive_backend = None;
            }
            if rollup_follows {
                cfg.conversations.rollup.extractive_backend = None;
                cfg.conversations.rollup.abstractive_backend = None;
            }
        }
        SlotId::Search => {
            let r = resolve_selection(sel, &reg)?;
            let dims = match sel {
                SlotSelection::Local { dims: Some(d), .. } => *d,
                _ => super::fallback_dims_for(&r.model).unwrap_or(cfg.embedding.dimensions),
            };
            cfg.embedding.provider = r.provider;
            cfg.embedding.model = r.model;
            cfg.embedding.dimensions = dims;
            cfg.embedding.openai_url = r.endpoint;
            cfg.embedding.api_key_ref = r.api_key_ref;
        }
        SlotId::Ask | SlotId::Compact | SlotId::Rollup => {
            let r = resolve_selection(sel, &reg)?;
            write_conversation_stage(&mut cfg, slot, &r)?;
        }
        SlotId::Summarize => match sel {
            SlotSelection::Local { model, .. } => {
                cfg.conversations.ask.summarize_model = Some(model.clone())
            }
            SlotSelection::Registry { .. } => bail!("this stage runs locally; pick a local model"),
        },
        SlotId::Reflector | SlotId::Curator => unreachable!("handled above"),
    }

    save_config(&cfg)?;
    get_slots()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_common::model::ModelEntry;

    // Env vars are process-global — serialize the tests below.
    static ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn smart_set_mirrors_following_stages_only() {
        let _g = ENV_TEST_LOCK.lock().unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let mut envg = mur_common::test_env::EnvGuard::hold();
        envg.set_var("MUR_HOME", tmp.path());

        let v = get_slots().unwrap();
        // Legacy behavior (pre-refactor) was `!follows_smart` here: a fresh
        // config's `ask.model` was its own hardcoded-ollama default,
        // independent of `cfg.llm`. Post-refactor, `backend: None` means
        // "inherit the smart slot" — so a fresh config genuinely does follow
        // smart from the start.
        assert!(v.ask.follows_smart);

        let sel = SlotSelection::Local {
            provider: "ollama".into(),
            model: mur_common::config::DEFAULT_LOCAL_LLM_MODEL.into(),
            base_url: "http://localhost:11434".into(),
            dims: None,
        };
        let v = set_slot(SlotId::Smart, &sel).unwrap();
        assert!(v.ask.follows_smart && v.compact.follows_smart && v.rollup.follows_smart);

        let sel2 = SlotSelection::Local {
            provider: "ollama".into(),
            model: "llama3:8b".into(),
            base_url: "http://localhost:11434".into(),
            dims: None,
        };
        let v = set_slot(SlotId::Smart, &sel2).unwrap();
        assert_eq!(v.ask.model, "llama3:8b");
        assert_eq!(v.rollup.model, "llama3:8b");

        envg.unset_var("MUR_HOME");
    }

    #[test]
    fn rollup_accepts_registry_selection_like_ask_and_compact() {
        let _g = ENV_TEST_LOCK.lock().unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let mut envg = mur_common::test_env::EnvGuard::hold();
        envg.set_var("MUR_HOME", tmp.path());

        let mut reg = ModelRegistry::default();
        reg.models.insert(
            "cloud-opus".into(),
            ModelEntry {
                provider: "anthropic".into(),
                model: "claude-opus-5".into(),
                base_url: Some("https://api.anthropic.com".into()),
                ..Default::default()
            },
        );
        reg.save_to(&ModelRegistry::default_path().unwrap())
            .unwrap();

        let sel = SlotSelection::Registry {
            ref_name: "cloud-opus".into(),
        };
        let v = set_slot(SlotId::Rollup, &sel).unwrap();
        assert_eq!(v.rollup.provider, "anthropic");
        assert_eq!(v.rollup.model, "claude-opus-5");

        let cfg = load_config().unwrap();
        let b = cfg
            .conversations
            .rollup
            .extractive_backend
            .clone()
            .expect("rollup takes an explicit Registry pin now, like ask/compact");
        assert_eq!(b.provider, "anthropic");
        assert_eq!(b.model, "claude-opus-5");
        assert_eq!(b.endpoint.as_deref(), Some("https://api.anthropic.com"));
        // I2 regression: write_conversation_stage() must pin the abstractive
        // half alongside the extractive one it has always pinned — leaving
        // it `None` would let it silently fall through effective_backend to
        // whatever `cfg.llm` (the smart slot) is, independent of this pin.
        let ab = cfg
            .conversations
            .rollup
            .abstractive_backend
            .expect("rollup's abstractive half is pinned alongside the extractive half");
        assert_eq!(ab.provider, "anthropic");
        assert_eq!(ab.model, "claude-opus-5");

        envg.unset_var("MUR_HOME");
    }

    #[test]
    fn compact_set_slot_pins_the_abstractive_half_too() {
        // Same I2 regression as above, exercised through the Compact arm of
        // write_conversation_stage() rather than Rollup.
        let _g = ENV_TEST_LOCK.lock().unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let mut envg = mur_common::test_env::EnvGuard::hold();
        envg.set_var("MUR_HOME", tmp.path());

        let mut reg = ModelRegistry::default();
        reg.models.insert(
            "cloud-opus".into(),
            ModelEntry {
                provider: "anthropic".into(),
                model: "claude-opus-5".into(),
                base_url: Some("https://api.anthropic.com".into()),
                ..Default::default()
            },
        );
        reg.save_to(&ModelRegistry::default_path().unwrap())
            .unwrap();

        let sel = SlotSelection::Registry {
            ref_name: "cloud-opus".into(),
        };
        set_slot(SlotId::Compact, &sel).unwrap();

        let cfg = load_config().unwrap();
        let ext = cfg
            .conversations
            .compact
            .extractive_backend
            .expect("compact extractive half pinned");
        assert_eq!(ext.provider, "anthropic");
        assert_eq!(ext.model, "claude-opus-5");
        let ab = cfg
            .conversations
            .compact
            .abstractive_backend
            .expect("compact's abstractive half is pinned alongside the extractive half");
        assert_eq!(ab.provider, "anthropic");
        assert_eq!(ab.model, "claude-opus-5");

        envg.unset_var("MUR_HOME");
    }

    #[test]
    fn smart_set_clears_all_six_backends_not_just_extractive_halves() {
        // N1 regression: After write_conversation_stage was enhanced to pin
        // BOTH extractive and abstractive halves (previously just extractive),
        // set_slot(Smart, new_model) must clear ALL six overrides for stages
        // that were pinned to the OLD smart value. Before this fix, when
        // set_slot tried to clear the backends, it only cleared the extractive
        // halves, leaving the abstractive halves pinned to the old smart value.
        // Result: ask/compact/rollup report the new smart model (from extractive)
        // but abstractive stages execute against the old smart (misreporting).
        let _g = ENV_TEST_LOCK.lock().unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let mut envg = mur_common::test_env::EnvGuard::hold();
        envg.set_var("MUR_HOME", tmp.path());

        let mut reg = ModelRegistry::default();
        reg.models.insert(
            "local-llm".into(),
            ModelEntry {
                provider: "ollama".into(),
                model: "llama2".into(),
                base_url: Some("http://localhost:11434".into()),
                ..Default::default()
            },
        );
        reg.models.insert(
            "cloud-opus".into(),
            ModelEntry {
                provider: "anthropic".into(),
                model: "claude-opus-5".into(),
                base_url: Some("https://api.anthropic.com".into()),
                ..Default::default()
            },
        );
        reg.save_to(&ModelRegistry::default_path().unwrap())
            .unwrap();

        // Set smart to local_llm first, so the stages can be pinned to match it
        let local_sel = SlotSelection::Registry {
            ref_name: "local-llm".into(),
        };
        set_slot(SlotId::Smart, &local_sel).unwrap();

        // Now pin all six backends explicitly to local_llm by calling set_slot
        // on each stage individually. These will match the current smart value.
        set_slot(SlotId::Ask, &local_sel).unwrap();
        set_slot(SlotId::Compact, &local_sel).unwrap();
        set_slot(SlotId::Rollup, &local_sel).unwrap();

        let cfg = load_config().unwrap();
        assert!(cfg.conversations.ask.backend.is_some());
        assert!(cfg.conversations.compact.extractive_backend.is_some());
        assert!(cfg.conversations.compact.abstractive_backend.is_some());
        assert!(cfg.conversations.rollup.extractive_backend.is_some());
        assert!(cfg.conversations.rollup.abstractive_backend.is_some());

        // Now call set_slot on Smart to a different model. Since all the
        // stages' backends match the local model (the current smart value),
        // the code detects they are "following" smart and should clear them
        // to follow the new smart value.
        let cloud_sel = SlotSelection::Registry {
            ref_name: "cloud-opus".into(),
        };
        set_slot(SlotId::Smart, &cloud_sel).unwrap();

        // With the fix, ALL backends should be None now (cleared to follow new Smart).
        // Without the fix, abstractive halves would still be Some(local_llm).
        let cfg = load_config().unwrap();
        assert!(
            cfg.conversations.ask.backend.is_none(),
            "ask.backend should be None (cleared to follow new Smart)"
        );
        assert!(
            cfg.conversations.compact.extractive_backend.is_none(),
            "compact.extractive_backend should be None (cleared to follow new Smart)"
        );
        assert!(
            cfg.conversations.compact.abstractive_backend.is_none(),
            "compact.abstractive_backend should be None (cleared to follow new Smart) — N1 regression fix"
        );
        assert!(
            cfg.conversations.rollup.extractive_backend.is_none(),
            "rollup.extractive_backend should be None (cleared to follow new Smart)"
        );
        assert!(
            cfg.conversations.rollup.abstractive_backend.is_none(),
            "rollup.abstractive_backend should be None (cleared to follow new Smart) — N1 regression fix"
        );

        envg.unset_var("MUR_HOME");
    }
}
