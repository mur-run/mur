//! The cached models.dev catalog: parse, look up, read from disk.
//!
//! `mur_core::model_prices` downloads it. This crate only reads the cached
//! file, so an agent process can use it without depending on `mur-core`.
//! Prices in the catalog are per 1,000,000 tokens; we convert to the per-1k
//! unit the registry uses (divide by 1000).

use anyhow::Result;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Cache filename under `~/.mur/cache/`.
pub const CACHE_FILE: &str = "model-prices.json";
/// Catalog cache freshness window.
pub const TTL_HOURS: u64 = 168; // 7 days

/// Resolved pricing for one model, in the registry's per-1k unit.
#[derive(Debug, Clone, PartialEq)]
pub struct PriceInfo {
    pub input_per_1k: f64,
    pub output_per_1k: f64,
    /// Prompt-cache read / write rates, when the catalog lists them.
    pub cache_read_per_1k: Option<f64>,
    pub cache_write_per_1k: Option<f64>,
    pub context_window: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RawProvider {
    #[serde(default)]
    models: HashMap<String, RawModel>,
}

#[derive(Debug, Deserialize)]
struct RawModel {
    #[serde(default)]
    cost: Option<RawCost>,
    #[serde(default)]
    limit: Option<RawLimit>,
}

#[derive(Debug, Deserialize)]
struct RawCost {
    #[serde(default)]
    input: Option<f64>,
    #[serde(default)]
    output: Option<f64>,
    #[serde(default)]
    cache_read: Option<f64>,
    #[serde(default)]
    cache_write: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct RawLimit {
    #[serde(default)]
    context: Option<u64>,
}

/// Parsed catalog: provider → (model → raw). Lookups apply unit conversion.
pub struct Catalog {
    providers: HashMap<String, RawProvider>,
}

/// Parse the models.dev JSON document.
pub fn parse_catalog(json: &str) -> Result<Catalog> {
    let providers: HashMap<String, RawProvider> = serde_json::from_str(json)?;
    Ok(Catalog { providers })
}

const PER_MILLION: f64 = 1_000_000.0 / 1_000.0; // = 1000: per-1M ÷ 1000 = per-1k

impl Catalog {
    /// Resolve `(provider, model)` to per-1k pricing. Matching order:
    /// exact → case-insensitive model → provider-namespaced id
    /// (`vendor/model`) resolved against the embedded vendor + model.
    pub fn lookup(&self, provider: &str, model: &str) -> Option<PriceInfo> {
        if let Some(p) = self.lookup_in(provider, model) {
            return Some(p);
        }
        // Namespaced id like "anthropic/claude-opus-4-8" (OpenRouter style).
        let (vendor, sub) = model.split_once('/')?;
        self.lookup_in(vendor, sub)
    }

    /// Does the catalog list this `(provider, model)` at all?
    ///
    /// Distinct from `lookup(..).is_some()`, which is also `None` for a model
    /// the catalog knows but prices incompletely. The doctor needs the
    /// difference: "the provider has never heard of this id" is a renamed or
    /// retired model, while "listed but unpriced" is only a display gap.
    pub fn knows(&self, provider: &str, model: &str) -> bool {
        if self.raw_of(provider, model).is_some() {
            return true;
        }
        match model.split_once('/') {
            Some((vendor, sub)) => self.raw_of(vendor, sub).is_some(),
            None => false,
        }
    }

    fn raw_of(&self, provider: &str, model: &str) -> Option<&RawModel> {
        let prov = self.providers.get(provider)?;
        prov.models.get(model).or_else(|| {
            prov.models
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(model))
                .map(|(_, v)| v)
        })
    }

    fn lookup_in(&self, provider: &str, model: &str) -> Option<PriceInfo> {
        let raw = self.raw_of(provider, model)?;
        let cost = raw.cost.as_ref()?;
        Some(PriceInfo {
            input_per_1k: cost.input? / PER_MILLION,
            output_per_1k: cost.output? / PER_MILLION,
            cache_read_per_1k: cost.cache_read.map(|r| r / PER_MILLION),
            cache_write_per_1k: cost.cache_write.map(|r| r / PER_MILLION),
            context_window: raw.limit.as_ref().and_then(|l| l.context),
        })
    }

    /// All model ids the catalog lists under `provider`, sorted.
    /// `None` when the catalog has no such provider.
    pub fn provider_models(&self, provider: &str) -> Option<Vec<String>> {
        let prov = self.providers.get(provider)?;
        let mut ids: Vec<String> = prov.models.keys().cloned().collect();
        ids.sort();
        Some(ids)
    }
}

/// Return the path where the catalog cache should be stored.
pub fn cache_path(mur_home: &Path) -> PathBuf {
    mur_home.join("cache").join(CACHE_FILE)
}

/// Load and parse the cached catalog if it exists and is fresh (within ttl_hours).
/// Returns None if the cache file is missing, stale, or unparseable.
pub fn load_cached(mur_home: &Path, ttl_hours: u64) -> Option<Catalog> {
    let path = cache_path(mur_home);
    let meta = std::fs::metadata(&path).ok()?;
    let age = meta.modified().ok()?.elapsed().ok()?;
    if age > std::time::Duration::from_secs(ttl_hours.saturating_mul(3600)) {
        return None;
    }
    let body = std::fs::read_to_string(&path).ok()?;
    parse_catalog(&body).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    const FIXTURE: &str = r#"{
      "anthropic": {
        "id": "anthropic",
        "models": {
          "claude-opus-4-8": { "cost": { "input": 5, "output": 25, "cache_read": 0.5, "cache_write": 6.25 }, "limit": { "context": 200000 } }
        }
      },
      "deepseek": {
        "id": "deepseek",
        "models": {
          "deepseek-v4-flash": { "cost": { "input": 0.07, "output": 0.28 }, "limit": { "context": 128000 } }
        }
      }
    }"#;

    #[test]
    fn parses_and_converts_per_million_to_per_1k() {
        let cat = parse_catalog(FIXTURE).unwrap();
        let p = cat.lookup("anthropic", "claude-opus-4-8").unwrap();
        // 5 per 1M  → 0.005 per 1k ; 25 per 1M → 0.025 per 1k
        assert!((p.input_per_1k - 0.005).abs() < 1e-12);
        assert!((p.output_per_1k - 0.025).abs() < 1e-12);
        assert_eq!(p.context_window, Some(200_000));
        assert!((p.cache_read_per_1k.unwrap() - 0.0005).abs() < 1e-12);
        assert!((p.cache_write_per_1k.unwrap() - 0.00625).abs() < 1e-12);
        let ds = cat.lookup("deepseek", "deepseek-v4-flash").unwrap();
        assert_eq!(
            ds.cache_read_per_1k, None,
            "unlisted cache rate stays unknown"
        );
    }

    #[test]
    fn lookup_miss_returns_none() {
        let cat = parse_catalog(FIXTURE).unwrap();
        assert!(cat.lookup("anthropic", "nonexistent-model").is_none());
        assert!(cat.lookup("no-such-provider", "x").is_none());
    }

    #[test]
    fn lookup_is_case_insensitive_on_model() {
        let cat = parse_catalog(FIXTURE).unwrap();
        assert!(cat.lookup("anthropic", "Claude-Opus-4-8").is_some());
    }

    #[test]
    fn lookup_matches_provider_namespaced_id() {
        // OpenRouter-style id "anthropic/claude-opus-4-8" under provider "openrouter"
        let cat = parse_catalog(FIXTURE).unwrap();
        let p = cat.lookup("openrouter", "anthropic/claude-opus-4-8");
        assert!(
            p.is_some(),
            "namespaced id should fall back to embedded provider/model"
        );
    }

    #[test]
    fn load_cached_returns_fresh_cache() {
        let tmp = TempDir::new().unwrap();
        let cache = cache_path(tmp.path());
        if let Some(parent) = cache.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&cache, FIXTURE).unwrap();

        let cat = load_cached(tmp.path(), TTL_HOURS).unwrap();
        let p = cat.lookup("anthropic", "claude-opus-4-8").unwrap();
        assert!((p.input_per_1k - 0.005).abs() < 1e-12);
    }

    #[test]
    fn load_cached_returns_none_for_stale_or_missing() {
        let tmp = TempDir::new().unwrap();
        // Missing cache
        assert!(load_cached(tmp.path(), TTL_HOURS).is_none());

        // Stale cache (write a very old cache with 0 TTL)
        let cache = cache_path(tmp.path());
        if let Some(parent) = cache.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&cache, FIXTURE).unwrap();
        assert!(load_cached(tmp.path(), 0).is_none());
    }

    /// u64::MAX * 3600 would overflow in debug builds (panic) before the
    /// saturating_mul fix.  Verify the offline stale-cache fallback path:
    /// `load_cached(_, u64::MAX)` must return Some and must NOT panic.
    #[test]
    fn stale_fallback_serves_cache_without_panic() {
        let tmp = TempDir::new().unwrap();
        let cache = cache_path(tmp.path());
        if let Some(parent) = cache.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&cache, FIXTURE).unwrap();
        // u64::MAX ttl means "accept any age" — must not overflow or panic.
        let cat = load_cached(tmp.path(), u64::MAX);
        assert!(cat.is_some(), "stale-cache fallback must return Some");
        let p = cat.unwrap().lookup("anthropic", "claude-opus-4-8").unwrap();
        assert!((p.input_per_1k - 0.005).abs() < 1e-12);
    }
}
