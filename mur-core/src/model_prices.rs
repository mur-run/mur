//! models.dev price catalog: best-effort cached fetch and registry lookups.
//! Parsing and the on-disk cache live in `mur-model-catalog`, below this
//! crate, because agent processes read the same file.

use std::path::Path;

pub use mur_model_catalog::{
    CACHE_FILE, Catalog, PriceInfo, TTL_HOURS, cache_path, load_cached, parse_catalog,
};

/// models.dev catalog endpoint (no auth required to read).
pub const CATALOG_URL: &str = "https://models.dev/api.json";
/// Per-request network timeout.
pub const TIMEOUT_SECS: u64 = 10; // used by Task 2 (fetch/cache)

/// Best-effort catalog handle: fresh cache → network fetch (+cache) → stale
/// cache. Unlike [`lookup`], the ladder stops at the first *catalog*, not the
/// first hit — a fresh cache that lacks one model does not trigger a refetch.
pub fn load_or_fetch(mur_home: &Path) -> Option<Catalog> {
    load_cached(mur_home, TTL_HOURS)
        .or_else(|| fetch_and_cache(mur_home))
        .or_else(|| load_cached(mur_home, u64::MAX))
}

/// Fetch the catalog from the network and write it to the cache.
/// Returns the parsed catalog on success; never panics, returns None on any failure.
fn fetch_and_cache(mur_home: &Path) -> Option<Catalog> {
    // `reqwest::blocking` builds its own runtime and panics if constructed
    // inside an existing Tokio runtime — and the `mur` CLI dispatches every
    // command inside `block_on`. Run the blocking HTTP on a dedicated OS
    // thread so it never sees an ambient runtime, regardless of caller.
    let body = std::thread::spawn(|| -> Option<String> {
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(TIMEOUT_SECS))
            .build()
            .ok()?;
        client.get(CATALOG_URL).send().ok()?.text().ok()
    })
    .join()
    .ok()
    .flatten()?;
    let cat = parse_catalog(&body).ok()?;
    let path = cache_path(mur_home);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &body).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
    Some(cat)
}

/// Resolve pricing for one model. Local tier short-circuits to zero with no IO.
/// Otherwise: fresh cache → network fetch (+cache) → stale cache.
/// All best-effort; returns None when nothing resolves.
pub fn lookup(
    mur_home: &Path,
    provider: &str,
    model: &str,
    tier_is_local: bool,
) -> Option<PriceInfo> {
    if tier_is_local {
        return Some(PriceInfo {
            input_per_1k: 0.0,
            output_per_1k: 0.0,
            cache_read_per_1k: Some(0.0),
            cache_write_per_1k: Some(0.0),
            context_window: None,
        });
    }
    // Try fresh cache first
    if let Some(cat) = load_cached(mur_home, TTL_HOURS).and_then(|cat| cat.lookup(provider, model))
    {
        return Some(cat);
    }
    // Try network fetch
    if let Some(cat) = fetch_and_cache(mur_home).and_then(|cat| cat.lookup(provider, model)) {
        return Some(cat);
    }
    // Fall back to stale cache
    load_cached(mur_home, u64::MAX).and_then(|cat| cat.lookup(provider, model))
}

/// Resolve pricing for a registry entry, asking the catalog under every vendor
/// name the entry implies (see [`ModelEntry::vendor_candidates`]).
///
/// Prefer this over [`lookup`] whenever you hold an entry: `provider` alone is
/// a wire protocol as often as a vendor, so a DeepSeek entry
/// (`provider: openai`) is priced only when `deepseek` is tried too.
pub fn lookup_entry(
    mur_home: &Path,
    entry: &mur_common::model::ModelEntry,
    tier_is_local: bool,
) -> Option<PriceInfo> {
    entry
        .vendor_candidates()
        .into_iter()
        .find_map(|vendor| lookup(mur_home, &vendor, &entry.model, tier_is_local))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn local_tier_short_circuits_without_network() {
        let tmp = TempDir::new().unwrap();
        let p = lookup(tmp.path(), "ollama", "llama3", true).unwrap();
        assert_eq!(
            p,
            PriceInfo {
                input_per_1k: 0.0,
                output_per_1k: 0.0,
                cache_read_per_1k: Some(0.0),
                cache_write_per_1k: Some(0.0),
                context_window: None
            }
        );
        // Verify no cache file was created
        let cache = cache_path(tmp.path());
        assert!(!cache.exists());
    }
}
