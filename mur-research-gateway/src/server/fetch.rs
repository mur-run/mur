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

/// A title is a label, and it is repeated on every page.
const MAX_TITLE_CHARS: usize = 512;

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

/// Page-addressing arguments. Omitted (or null) means "first page, no
/// expectation"; a supplied value of the wrong type is an error, because
/// reading it as the default would serve page one forever.
pub(crate) fn page_args(args: &serde_json::Value) -> Result<(usize, Option<String>), String> {
    let given = |name: &str| args.get(name).filter(|v| !v.is_null());
    let start = match given(ARG_START_INDEX) {
        None => 0,
        Some(v) => v
            .as_u64()
            .map(|v| usize::try_from(v).unwrap_or(usize::MAX))
            .ok_or_else(|| format!("'{ARG_START_INDEX}' must be a non-negative integer"))?,
    };
    let expect = match given(ARG_EXPECT_DIGEST) {
        None => None,
        Some(v) => v
            .as_str()
            .map(|s| Some(s.to_string()).filter(|s| !s.is_empty()))
            .ok_or_else(|| format!("'{ARG_EXPECT_DIGEST}' must be a string"))?,
    };
    Ok((start, expect))
}

/// The whole document for `key`: from the cache, or from `fetch` (stored only
/// on success). The bool is `true` when the network was actually used.
pub(crate) async fn cached_or_fetch<E, F, Fut>(
    cache: &mut FetchCache,
    key: CacheKey,
    clock: impl Fn() -> Instant,
    fetch: F,
) -> Result<(FetchResult, bool), E>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<FetchResult, E>>,
{
    if let Some(hit) = cache.get(&key, clock()) {
        return Ok((hit, false));
    }
    let mut fresh = fetch().await?;
    if let Some(t) = &mut fresh.title
        && let Some((cut, _)) = t.char_indices().nth(MAX_TITLE_CHARS)
    {
        t.truncate(cut);
    }
    // The TTL runs from completion: a slow render must not arrive expired.
    cache.insert(key, &fresh, clock());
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
            let (d, _) = cached_or_fetch::<(), _, _>(
                &mut cache,
                key(),
                || now,
                || {
                    calls.set(calls.get() + 1);
                    let text = format!("version {} of a long dynamic page body", calls.get());
                    async move { Ok(doc(&text)) }
                },
            )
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
        let r = cached_or_fetch(
            &mut cache,
            key(),
            || now,
            || async { Err::<FetchResult, _>("boom") },
        )
        .await;
        assert!(r.is_err());
        let (_, fetched) =
            cached_or_fetch::<(), _, _>(&mut cache, key(), || now, || async { Ok(doc("ok")) })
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
            cached_or_fetch::<(), _, _>(&mut cache, key(), Instant::now, || {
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
    fn page_args_default_when_omitted_and_reject_bad_values() {
        let j = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
        assert_eq!(page_args(&j("{}")), Ok((0, None)));
        assert_eq!(
            page_args(&j(r#"{"start_index":null,"expect_digest":""}"#)),
            Ok((0, None))
        );
        assert_eq!(
            page_args(&j(r#"{"start_index":40,"expect_digest":"ab"}"#)),
            Ok((40, Some("ab".into())))
        );
        for bad in [
            r#"{"start_index":"20000"}"#,
            r#"{"start_index":-1}"#,
            r#"{"expect_digest":7}"#,
        ] {
            assert!(page_args(&j(bad)).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn ttl_runs_from_the_end_of_the_fetch() {
        let cfg = FetchCacheCfg::default();
        let ttl = cfg.ttl;
        let mut cache = FetchCache::new(cfg);
        let t0 = Instant::now();
        let now = Cell::new(t0);
        cached_or_fetch::<(), _, _>(
            &mut cache,
            key(),
            || now.get(),
            || {
                now.set(t0 + ttl * 2); // the fetch outlasts the TTL
                async { Ok(doc("slow")) }
            },
        )
        .await
        .unwrap();
        let (_, fetched) = cached_or_fetch::<(), _, _>(
            &mut cache,
            key(),
            || now.get(),
            || async { Ok(doc("again")) },
        )
        .await
        .unwrap();
        assert!(!fetched);
    }

    #[tokio::test]
    async fn an_expired_copy_that_changed_is_flagged_on_the_next_page() {
        let cfg = FetchCacheCfg::default();
        let ttl = cfg.ttl;
        let mut cache = FetchCache::new(cfg);
        let t0 = Instant::now();
        let (first, _) = cached_or_fetch::<(), _, _>(
            &mut cache,
            key(),
            || t0,
            || async { Ok(doc("old content")) },
        )
        .await
        .unwrap();
        let digest = to_page(first, 0, 3, None).content_digest;
        let (next, _) = cached_or_fetch::<(), _, _>(
            &mut cache,
            key(),
            || t0 + ttl,
            || async { Ok(doc("new content")) },
        )
        .await
        .unwrap();
        assert!(to_page(next, 3, 3, Some(&digest)).content_changed);
    }

    #[tokio::test]
    async fn a_long_title_is_capped() {
        let mut cache = FetchCache::new(FetchCacheCfg::default());
        let (d, _) = cached_or_fetch::<(), _, _>(&mut cache, key(), Instant::now, || async {
            let mut d = doc("x");
            d.title = Some("é".repeat(MAX_TITLE_CHARS + 50));
            Ok(d)
        })
        .await
        .unwrap();
        assert_eq!(d.title.unwrap().chars().count(), MAX_TITLE_CHARS);
    }
}
