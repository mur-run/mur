// mur-research-gateway/src/fetcher/cache.rs
//
// In-memory page cache for `fetch` (spec §4a). Every page of one read is cut
// from the same extracted copy, so a dynamic page cannot shift between
// page 1 and page 2, and a long document is downloaded once rather than once
// per page. Memory only, per gateway process, bounded by TTL, entry count and
// total characters. Errors are never stored.

use crate::config::FetchCacheCfg;
use crate::fetcher::FetchResult;
use std::collections::HashMap;
use std::time::Instant;

/// How the document was asked for — a rendered copy differs from a plain GET.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RenderMode {
    Plain,
    Rendered,
    Chrome,
}

impl RenderMode {
    pub fn from_args(render: bool, chrome: bool) -> Self {
        match (render, chrome) {
            (false, _) => Self::Plain,
            (true, false) => Self::Rendered,
            (true, true) => Self::Chrome,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CacheKey {
    url: String,
    render: RenderMode,
}

impl CacheKey {
    pub fn new(url: &str, render: RenderMode) -> Self {
        Self {
            url: normalize_url(url, render != RenderMode::Plain),
            render,
        }
    }
}

/// Lowercased scheme and host, default port dropped, query kept (it usually
/// selects the content). The fragment is dropped for a plain GET, which never
/// sends it, and kept for a browser render, where a hash-routed app picks the
/// document with it. Unparseable input is used verbatim.
pub fn normalize_url(raw: &str, keep_fragment: bool) -> String {
    match url::Url::parse(raw.trim()) {
        Ok(mut u) => {
            if !keep_fragment {
                u.set_fragment(None);
            }
            // `Url` already lowercases scheme/host and drops a default port.
            u.to_string()
        }
        Err(_) => raw.trim().to_string(),
    }
}

/// Every string an entry keeps alive, not only the body: a short page with a
/// huge title or URL must not slip under the cache's budget.
fn retained_chars(key: &CacheKey, r: &FetchResult) -> usize {
    [
        key.url.as_str(),
        r.url.as_str(),
        r.title.as_deref().unwrap_or(""),
        r.text.as_str(),
    ]
    .iter()
    .map(|s| s.chars().count())
    .sum()
}

struct Entry {
    result: FetchResult,
    chars: usize,
    inserted: Instant,
    last_used: u64,
}

pub struct FetchCache {
    cfg: FetchCacheCfg,
    entries: HashMap<CacheKey, Entry>,
    total_chars: usize,
    tick: u64,
}

impl FetchCache {
    pub fn new(cfg: FetchCacheCfg) -> Self {
        Self {
            cfg,
            entries: HashMap::new(),
            total_chars: 0,
            tick: 0,
        }
    }

    fn is_expired(&self, e: &Entry, now: Instant) -> bool {
        now.saturating_duration_since(e.inserted) >= self.cfg.ttl
    }

    /// A fresh copy for `key`, if one is held. An expired copy is dropped.
    pub fn get(&mut self, key: &CacheKey, now: Instant) -> Option<FetchResult> {
        let expired = self
            .entries
            .get(key)
            .is_some_and(|e| self.is_expired(e, now));
        if expired {
            self.remove(key);
            return None;
        }
        self.tick += 1;
        let tick = self.tick;
        self.entries.get_mut(key).map(|e| {
            e.last_used = tick;
            e.result.clone()
        })
    }

    /// Store a successful fetch. A document larger than the whole char budget
    /// is served by the caller but not stored; `max_entries == 0` stores nothing.
    pub fn insert(&mut self, key: CacheKey, result: &FetchResult, now: Instant) {
        let chars = retained_chars(&key, result);
        if self.cfg.max_entries == 0 || chars > self.cfg.max_chars {
            return;
        }
        self.remove(&key);
        // Expired copies go first: LRU order ignores age, so a dead entry that
        // was read recently would otherwise push out a live one.
        self.drop_expired(now);
        while !self.entries.is_empty()
            && (self.entries.len() >= self.cfg.max_entries
                || self.total_chars + chars > self.cfg.max_chars)
        {
            self.evict_lru();
        }
        self.tick += 1;
        self.total_chars += chars;
        self.entries.insert(
            key,
            Entry {
                result: result.clone(),
                chars,
                inserted: now,
                last_used: self.tick,
            },
        );
    }

    fn remove(&mut self, key: &CacheKey) {
        if let Some(e) = self.entries.remove(key) {
            self.total_chars -= e.chars;
        }
    }

    fn drop_expired(&mut self, now: Instant) {
        let dead: Vec<CacheKey> = self
            .entries
            .iter()
            .filter(|(_, e)| self.is_expired(e, now))
            .map(|(k, _)| k.clone())
            .collect();
        for k in &dead {
            self.remove(k);
        }
    }

    fn evict_lru(&mut self) {
        let oldest = self
            .entries
            .iter()
            .min_by_key(|(_, e)| e.last_used)
            .map(|(k, _)| k.clone());
        if let Some(k) = oldest {
            self.remove(&k);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn cfg(max_entries: usize, max_chars: usize) -> FetchCacheCfg {
        FetchCacheCfg {
            ttl: Duration::from_secs(60),
            max_entries,
            max_chars,
        }
    }

    fn doc(text: &str) -> FetchResult {
        FetchResult {
            url: "https://a.test/".into(),
            status: 200,
            title: None,
            text: text.into(),
            tier: 1,
        }
    }

    fn key(url: &str) -> CacheKey {
        CacheKey::new(url, RenderMode::Plain)
    }

    #[test]
    fn hit_returns_the_stored_copy() {
        let mut c = FetchCache::new(cfg(4, 1000));
        let now = Instant::now();
        c.insert(key("https://a.test/x"), &doc("v1"), now);
        assert_eq!(c.get(&key("https://a.test/x"), now).unwrap().text, "v1");
    }

    #[test]
    fn render_modes_are_separate_entries() {
        let mut c = FetchCache::new(cfg(4, 1000));
        let now = Instant::now();
        c.insert(key("https://a.test/"), &doc("plain"), now);
        let rendered = CacheKey::new("https://a.test/", RenderMode::Rendered);
        assert!(c.get(&rendered, now).is_none());
        assert_eq!(RenderMode::from_args(true, true), RenderMode::Chrome);
        assert_eq!(RenderMode::from_args(false, true), RenderMode::Plain);
    }

    #[test]
    fn normalization_merges_equivalent_urls_but_keeps_query() {
        assert_eq!(
            normalize_url("HTTPS://A.Test:443/p?q=1#frag", false),
            normalize_url("https://a.test/p?q=1", false)
        );
        assert_ne!(
            normalize_url("https://a.test/p?q=1", false),
            normalize_url("https://a.test/p?q=2", false)
        );
        assert_eq!(normalize_url("not a url", false), "not a url");
    }

    #[test]
    fn entries_expire_after_ttl() {
        let mut c = FetchCache::new(cfg(4, 1000));
        let t0 = Instant::now();
        c.insert(key("https://a.test/"), &doc("v1"), t0);
        assert!(
            c.get(&key("https://a.test/"), t0 + Duration::from_secs(59))
                .is_some()
        );
        assert!(
            c.get(&key("https://a.test/"), t0 + Duration::from_secs(60))
                .is_none()
        );
        assert_eq!(c.len(), 0);
    }

    #[test]
    fn entry_cap_evicts_least_recently_used() {
        let mut c = FetchCache::new(cfg(2, 1000));
        let now = Instant::now();
        c.insert(key("https://a.test/1"), &doc("one"), now);
        c.insert(key("https://a.test/2"), &doc("two"), now);
        c.get(&key("https://a.test/1"), now); // 2 is now the LRU
        c.insert(key("https://a.test/3"), &doc("three"), now);
        assert!(c.get(&key("https://a.test/1"), now).is_some());
        assert!(c.get(&key("https://a.test/2"), now).is_none());
        assert!(c.get(&key("https://a.test/3"), now).is_some());
    }

    #[test]
    fn char_cap_evicts_until_it_fits() {
        let mut c = FetchCache::new(cfg(10, 100));
        let now = Instant::now();
        c.insert(key("https://a.test/1"), &doc("aaaa"), now);
        c.insert(key("https://a.test/2"), &doc("bbbb"), now);
        c.insert(key("https://a.test/3"), &doc("cccc"), now);
        assert!(c.get(&key("https://a.test/1"), now).is_none());
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn oversize_document_is_not_stored() {
        let mut c = FetchCache::new(cfg(10, 3));
        let now = Instant::now();
        c.insert(key("https://a.test/"), &doc("too long"), now);
        assert_eq!(c.len(), 0);
    }

    #[test]
    fn expired_entries_are_dropped_before_live_ones() {
        let config = cfg(2, 1000);
        let ttl = config.ttl;
        let mut c = FetchCache::new(config);
        let start = Instant::now();
        let mid = start + ttl / 2;
        c.insert(key("https://a.test/old"), &doc("old"), start);
        c.insert(key("https://a.test/live"), &doc("live"), mid);
        // Read `old` last, so plain LRU would evict `live`.
        assert!(c.get(&key("https://a.test/old"), mid).is_some());
        let later = start + ttl;
        c.insert(key("https://a.test/new"), &doc("new"), later);
        assert!(c.get(&key("https://a.test/live"), later).is_some());
        assert!(c.get(&key("https://a.test/new"), later).is_some());
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn zero_entries_disables_the_cache() {
        let mut c = FetchCache::new(cfg(0, 1000));
        let now = Instant::now();
        c.insert(key("https://a.test/"), &doc("v1"), now);
        assert!(c.get(&key("https://a.test/"), now).is_none());
    }

    #[test]
    fn reinsert_replaces_without_leaking_char_budget() {
        let mut c = FetchCache::new(cfg(10, 100));
        let now = Instant::now();
        c.insert(key("https://a.test/"), &doc("aaaa"), now);
        c.insert(key("https://a.test/"), &doc("bbbb"), now);
        c.insert(key("https://a.test/2"), &doc("cccc"), now);
        assert_eq!(c.len(), 2, "replacing an entry must free its chars");
    }

    #[test]
    fn rendered_keys_keep_the_fragment_plain_keys_do_not() {
        let k = |u, m| CacheKey::new(u, m);
        for mode in [RenderMode::Rendered, RenderMode::Chrome] {
            assert!(k("https://a.test/#/one", mode) != k("https://a.test/#/two", mode));
        }
        assert!(
            k("https://a.test/#one", RenderMode::Plain)
                == k("https://a.test/#two", RenderMode::Plain)
        );
    }

    #[test]
    fn oversized_metadata_counts_against_the_budget() {
        let mut c = FetchCache::new(cfg(10, 100));
        let mut d = doc("small");
        d.title = Some("t".repeat(200));
        let now = Instant::now();
        c.insert(key("https://a.test/"), &d, now);
        assert_eq!(c.len(), 0);
    }
}
