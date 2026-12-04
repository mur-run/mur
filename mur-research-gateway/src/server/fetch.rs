// mur-research-gateway/src/server/fetch.rs
//
// `fetch`'s paging layer (spec §4–§4b): resolve the whole document once
// (cache hit, or a network fetch whose success fills the cache), then cut the
// requested page from it and stamp it with the document's digest.

use crate::fetcher::FetchResult;
use crate::fetcher::cache::{CacheKey, FetchCache};
use crate::fetcher::paging::{self, CONTENT_CHANGED_MARKER};
use serde::Serialize;
use std::future::Future;
use std::time::Instant;

/// `fetch`'s page-addressing arguments.
pub(crate) const ARG_START_INDEX: &str = "start_index";
pub(crate) const ARG_EXPECT_DIGEST: &str = "expect_digest";

/// What the worker gets back for one page.
#[derive(Debug, Serialize)]
pub(crate) struct FetchPage {
    pub url: String,
    pub status: u16,
    pub title: Option<String>,
    pub text: String,
    pub tier: u8,
    pub start_index: usize,
    pub total_chars: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_start_index: Option<usize>,
    pub content_digest: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub content_changed: bool,
}

/// Page-addressing arguments, read leniently: anything missing or malformed
/// is "first page, no expectation".
pub(crate) fn page_args(args: &serde_json::Value) -> (usize, Option<String>) {
    let start = args
        .get(ARG_START_INDEX)
        .and_then(|v| v.as_u64())
        .map_or(0, |v| usize::try_from(v).unwrap_or(usize::MAX));
    let expect = args
        .get(ARG_EXPECT_DIGEST)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (start, expect)
}

/// The whole document for `key`: from the cache, or from `fetch` (stored only
/// on success). The bool is `true` when the network was actually used.
pub(crate) async fn cached_or_fetch<E, F, Fut>(
    cache: &mut FetchCache,
    key: CacheKey,
    now: Instant,
    fetch: F,
) -> Result<(FetchResult, bool), E>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<FetchResult, E>>,
{
    if let Some(hit) = cache.get(&key, now) {
        return Ok((hit, false));
    }
    let fresh = fetch().await?;
    cache.insert(key, &fresh, now);
    Ok((fresh, true))
}

/// Cut one page from the whole document. A digest mismatch is flagged and
/// marked, never silently served as a continuation.
pub(crate) fn to_page(
    doc: FetchResult,
    start: usize,
    max_chars: usize,
    expect_digest: Option<&str>,
) -> FetchPage {
    let digest = paging::content_digest(&doc.text);
    let cut = paging::page(&doc.text, start, max_chars);
    let changed = expect_digest.is_some_and(|d| d != digest);
    let body = cut.render();
    FetchPage {
        url: doc.url,
        status: doc.status,
        title: doc.title,
        text: if changed {
            format!("{CONTENT_CHANGED_MARKER}\n{body}")
        } else {
            body
        },
        tier: doc.tier,
        start_index: start,
        total_chars: cut.total_chars,
        next_start_index: cut.next_start_index,
        content_digest: digest,
        content_changed: changed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FetchCacheCfg;
    use crate::fetcher::cache::RenderMode;
    use std::cell::Cell;

    fn doc(text: &str) -> FetchResult {
        FetchResult {
            url: "https://a.test/".into(),
            status: 200,
            title: Some("t".into()),
            text: text.into(),
            tier: 1,
        }
    }

    fn key() -> CacheKey {
        CacheKey::new("https://a.test/", RenderMode::Plain)
    }

    /// The point of the cache: a page that changes on every fetch still
    /// reads back whole, and the site is hit once.
    #[tokio::test]
    async fn pages_of_a_shifting_document_concatenate_from_one_copy() {
        let mut cache = FetchCache::new(FetchCacheCfg::default());
        let calls = Cell::new(0);
        let now = Instant::now();
        let mut start = 0;
        let mut joined = String::new();
        let mut digest: Option<String> = None;
        loop {
            let (d, _) = cached_or_fetch::<(), _, _>(&mut cache, key(), now, || {
                calls.set(calls.get() + 1);
                let text = format!("version {} of a long dynamic page body", calls.get());
                async move { Ok(doc(&text)) }
            })
            .await
            .unwrap();
            let p = to_page(d, start, 7, digest.as_deref());
            assert!(!p.content_changed);
            joined.push_str(p.text.split("\n…[truncated").next().unwrap());
            digest = Some(p.content_digest.clone());
            match p.next_start_index {
                Some(n) => start = n,
                None => break,
            }
        }
        assert_eq!(calls.get(), 1);
        assert_eq!(joined, "version 1 of a long dynamic page body");
    }

    #[tokio::test]
    async fn errors_are_not_cached() {
        let mut cache = FetchCache::new(FetchCacheCfg::default());
        let now = Instant::now();
        let r = cached_or_fetch(&mut cache, key(), now, || async {
            Err::<FetchResult, _>("boom")
        })
        .await;
        assert!(r.is_err());
        let (_, fetched) =
            cached_or_fetch::<(), _, _>(&mut cache, key(), now, || async { Ok(doc("ok")) })
                .await
                .unwrap();
        assert!(fetched, "the failed attempt must not have left an entry");
    }

    #[tokio::test]
    async fn disabled_cache_refetches_every_page() {
        let cfg = FetchCacheCfg {
            max_entries: 0,
            ..FetchCacheCfg::default()
        };
        let mut cache = FetchCache::new(cfg);
        let calls = Cell::new(0);
        for _ in 0..3 {
            cached_or_fetch::<(), _, _>(&mut cache, key(), Instant::now(), || {
                calls.set(calls.get() + 1);
                async { Ok(doc("x")) }
            })
            .await
            .unwrap();
        }
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn digest_mismatch_is_flagged_and_marked() {
        let p = to_page(doc("new copy"), 3, 100, Some("0000000000000000"));
        assert!(p.content_changed);
        assert!(p.text.starts_with(CONTENT_CHANGED_MARKER));
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["content_changed"], true);
    }

    #[test]
    fn matching_digest_is_a_clean_continuation() {
        let d = paging::content_digest("same copy");
        let p = to_page(doc("same copy"), 5, 100, Some(&d));
        assert!(!p.content_changed);
        assert_eq!(p.text, "copy");
        let v = serde_json::to_value(&p).unwrap();
        assert!(v.get("content_changed").is_none());
        assert!(v.get("next_start_index").is_none());
        assert_eq!(v["total_chars"], 9);
    }

    #[test]
    fn page_args_are_lenient() {
        assert_eq!(page_args(&serde_json::json!({})), (0, None));
        assert_eq!(
            page_args(&serde_json::json!({"start_index": "x", "expect_digest": ""})),
            (0, None)
        );
        assert_eq!(
            page_args(&serde_json::json!({"start_index": 40, "expect_digest": "ab"})),
            (40, Some("ab".into()))
        );
    }
}
