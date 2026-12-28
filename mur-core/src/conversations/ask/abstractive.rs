//! Phase 3.5 Stage 1b — LLM-abstractive hit compression.
//!
//! Sits between Phase 3.4's heuristic Stage 1 and the existing Stage 2
//! (drop-oldest-history) in `prompt::render`'s overflow cascade. Per-hit,
//! largest-first, sequential; every call is wrapped in a 5-second timeout
//! and soft-fails (warn + keep original). Results cache to
//! `~/.mur/conversations/cache/abstractive/<sha256>.txt`.
//!
//! See `docs/superpowers/specs/2026-04-22-mur-conversations-phase-3-5-design.md`.

use super::cache;
use super::retrieve::ResolvedHit;
use crate::conversations::backend::{ChatBackend, ChatRequest};
use std::time::Duration;

/// Prompt-version marker baked into cache keys. Bump when the prompt template
/// or validator changes — existing cached entries become natural misses
/// rather than needing a sweep.
pub const PROMPT_VERSION: &str = "mur-abstract-v1";

/// Fixed per-call timeout. Hardcoded by design (see spec §2 non-goals).
pub const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// Floor for `target_tokens_per_hit` — never ask the LLM to squeeze below
/// ~60 tokens (prevents degenerate 1-word summaries).
pub const MIN_TARGET_TOKENS_PER_HIT: usize = 60;

/// Minimum content length before Stage 1b considers a hit. Mirrors
/// `compress::COMPRESS_MIN_CHARS` — no LLM call is worth it for < 400 chars.
pub const MIN_CONTENT_CHARS: usize = 400;

const SYSTEM_TEMPLATE: &str = "You compress text for retrieval context. Preserve entities, \
dates, numbers, and decisions. Do not add facts. Output only the summary — no preamble, \
no markdown.";

fn user_template(target_tokens: usize, content: &str) -> String {
    format!("Summarize the following in ≤{target_tokens} tokens.\n\n{content}")
}

/// Per-run Stage 1b context. Built once in `ask_stream` from `AskConfig`.
pub struct AbstractiveCtx<'a> {
    pub backend: &'a dyn ChatBackend,
    pub model: &'a str,
    pub timeout: Duration,
    pub root_override: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompressOutcome {
    /// Fresh compression — Ollama call succeeded, cache was written.
    Compressed,
    /// Cache short-circuited — no LLM call made.
    CacheHit,
    /// Soft-fail — reason tag. See `skip_reason::*` constants.
    Skipped(&'static str),
}

pub mod skip_reason {
    pub const TIMEOUT: &str = "timeout";
    pub const EMPTY: &str = "empty";
    pub const NOT_SHORTER: &str = "not_shorter";
    /// Backwards-compat constant name (still emitted in JSON output as
    /// `"ollama_err"`). Semantically this is now a generic backend-error
    /// tag — Stage 1b sees it any time `ChatBackend::generate` returns Err
    /// (cloud HTTP failures, Ollama unreachable, etc.). Do NOT rename.
    pub const OLLAMA_ERR: &str = "ollama_err";
    pub const TOO_SHORT: &str = "too_short";
    /// The hit was already compressed by an earlier stage (Phase 3.4's
    /// heuristic). Re-summarising an extract compounds information loss
    /// without justifying the LLM latency — we leave the Heuristic output
    /// in place and let Stage 2/3 (drop history, shrink hits) handle any
    /// remaining overflow.
    pub const ALREADY_COMPRESSED: &str = "already_compressed";
}

/// Aggregated stats from one `run_stage_1b` invocation. Drives log lines
/// and JSON output. `skipped` is per-hit detail for `tracing::warn!`.
#[derive(Debug)]
pub struct Stage1bSummary {
    pub processed: usize,
    pub compressed_count: usize,
    pub cache_hits: usize,
    pub skipped: Vec<(usize, &'static str)>,
    pub duration_ms: u64,
}

/// Serializable slim projection for `AskResponse.stage_1b`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct Stage1bStats {
    pub compressed_count: usize,
    pub cache_hits: usize,
    pub skipped_count: usize,
    pub duration_ms: u64,
}

impl Stage1bSummary {
    pub fn to_stats(&self) -> Stage1bStats {
        Stage1bStats {
            compressed_count: self.compressed_count,
            cache_hits: self.cache_hits,
            skipped_count: self.skipped.len(),
            duration_ms: self.duration_ms,
        }
    }
}

/// Compress one hit. Soft-fails on every error path; never bubbles up.
///
/// Algorithm (spec §5):
/// 1. Short-circuit if content < `MIN_CONTENT_CHARS` → `Skipped(TOO_SHORT)`.
/// 2. Compute cache key. If hit, load and apply. Return `CacheHit`.
/// 3. Call Ollama wrapped in `tokio::time::timeout(ctx.timeout)`.
/// 4. Validate: non-empty after trim, strictly shorter than original.
/// 5. On success: write cache, mutate `hit.snippet`, tag `compressed =
///    Some(Abstractive)`, return `Compressed`.
pub async fn compress_hit(
    ctx: &AbstractiveCtx<'_>,
    hit: &mut ResolvedHit,
    target_tokens: usize,
) -> CompressOutcome {
    if hit.snippet.len() < MIN_CONTENT_CHARS {
        return CompressOutcome::Skipped(skip_reason::TOO_SHORT);
    }
    let target = target_tokens.max(MIN_TARGET_TOKENS_PER_HIT);
    let key = cache::cache_key(ctx.model, target, &hit.snippet);

    if let Some(cached) = cache::cache_get(&key, ctx.root_override) {
        if !cached.is_empty() && cached.len() < hit.snippet.len() {
            hit.snippet = cached;
            hit.compressed = Some(super::Compression::Abstractive);
            return CompressOutcome::CacheHit;
        }
        // Cached value invalid (empty, or unexpectedly not-shorter because
        // hit content drifted). Evict the bad entry so a future run with the
        // same key doesn't keep reading-and-discarding it — this closes the
        // poisoning cycle flagged in the Phase 3.5 code review (H2). If the
        // fresh call below also fails, the state is "no cache entry" rather
        // than "persistent bad entry".
        tracing::debug!(
            key,
            cached_len = cached.len(),
            orig_len = hit.snippet.len(),
            "cache entry present but invalid, evicting + retrying"
        );
        cache::cache_remove(&key, ctx.root_override);
    }

    let prompt = user_template(target, &hit.snippet);
    let req = ChatRequest {
        model: ctx.model,
        user: &prompt,
        system: Some(SYSTEM_TEMPLATE),
        max_tokens: target as u32 * 2,
        temperature: Some(0.0),
        stop: vec![],
        // P3 caching: SYSTEM_TEMPLATE is ~30 tokens, far below the 2048
        // cacheable minimum (spec §5.2). Set true if SYSTEM_TEMPLATE grows
        // past 2048 tokens.
        cache_system: false,
        cache_user_prefix: None,
    };

    let call = ctx.backend.generate(req);
    let out = match tokio::time::timeout(ctx.timeout, call).await {
        Err(_) => {
            tracing::warn!(target, len = hit.snippet.len(), "stage-1b timeout");
            return CompressOutcome::Skipped(skip_reason::TIMEOUT);
        }
        Ok(Err(e)) => {
            tracing::warn!(target, err = ?e, "stage-1b backend error");
            return CompressOutcome::Skipped(skip_reason::OLLAMA_ERR);
        }
        Ok(Ok(resp)) => resp.text,
    };

    let trimmed = out.trim().to_string();
    if trimmed.is_empty() {
        return CompressOutcome::Skipped(skip_reason::EMPTY);
    }
    if trimmed.len() >= hit.snippet.len() {
        return CompressOutcome::Skipped(skip_reason::NOT_SHORTER);
    }

    if let Err(e) = cache::cache_put(&key, &trimmed, ctx.root_override) {
        // Cache write failure is non-fatal — still apply the summary.
        tracing::warn!(key, err = ?e, "stage-1b cache write failed");
    }

    hit.snippet = trimmed;
    hit.compressed = Some(super::Compression::Abstractive);
    CompressOutcome::Compressed
}

/// Orchestrate Stage 1b: sort hits largest-first, sequentially compress
/// until the token budget is met or candidates are exhausted.
///
/// `initial_cur_tokens` is the caller's pre-computed overshoot used to
/// enter the loop; per-iteration we call `measure_tokens(hits)` for the
/// ground-truth post-compression token count (H1 from the Phase 3.5
/// review — the old per-hit `len/4` delta proxy drifts from the real
/// prompt size because it doesn't count system prompt, markdown ceremony,
/// or response_tokens floor).
///
/// Hits already marked `Compression::Heuristic` by Phase 3.4 Stage 1 are
/// skipped with `skip_reason::ALREADY_COMPRESSED` to avoid double-compression
/// that compounds information loss (H3 from the review).
///
/// Invariants:
/// - Sorted by `hit.snippet.len()` descending at entry — stable sort by
///   original index on ties so deterministic.
/// - Early-exits when `measure_tokens` reports ≤ max.
/// - `target_tokens_per_hit` floored at `MIN_TARGET_TOKENS_PER_HIT`.
pub async fn run_stage_1b<F>(
    ctx: &AbstractiveCtx<'_>,
    hits: &mut [ResolvedHit],
    initial_cur_tokens: usize,
    max_context_tokens: usize,
    measure_tokens: F,
) -> Stage1bSummary
where
    F: Fn(&[ResolvedHit]) -> usize,
{
    let start = std::time::Instant::now();
    let mut summary = Stage1bSummary {
        processed: 0,
        compressed_count: 0,
        cache_hits: 0,
        skipped: Vec::new(),
        duration_ms: 0,
    };
    if initial_cur_tokens <= max_context_tokens {
        summary.duration_ms = start.elapsed().as_millis() as u64;
        return summary;
    }

    // Index list sorted largest-first (by snippet byte length). Keep indices so
    // we can mutate the original slice in place via &mut hits[idx].
    let mut order: Vec<usize> = (0..hits.len()).collect();
    order.sort_by(|&a, &b| {
        hits[b]
            .snippet
            .len()
            .cmp(&hits[a].snippet.len())
            .then(a.cmp(&b))
    });

    let total = order.len();

    for (k, idx) in order.into_iter().enumerate() {
        // H1: re-measure against the real rebuilt prompt each iteration
        // rather than tracking a drifting `cur_tokens` variable.
        let cur_tokens = measure_tokens(hits);
        if cur_tokens <= max_context_tokens {
            break;
        }

        // H3: if Stage 1 already compressed this hit, leave its extract
        // alone. The hit is still counted against `processed` so the
        // skipped taxonomy is complete, but we never charge an LLM call.
        if matches!(hits[idx].compressed, Some(super::Compression::Heuristic)) {
            summary.processed += 1;
            summary.skipped.push((idx, skip_reason::ALREADY_COMPRESSED));
            continue;
        }

        let overshoot = cur_tokens.saturating_sub(max_context_tokens);
        let rem_denom = total - k; // always ≥ 1 (k < total inside the loop)
        // ceil-div for "share out" the overshoot reduction across remaining hits.
        let reduce_by = overshoot.div_ceil(rem_denom);
        let cur_hit_tokens = hits[idx].snippet.len() / 4;
        let target = cur_hit_tokens
            .saturating_sub(reduce_by)
            .max(MIN_TARGET_TOKENS_PER_HIT);

        let outcome = compress_hit(ctx, &mut hits[idx], target).await;
        summary.processed += 1;
        match outcome {
            CompressOutcome::Compressed => summary.compressed_count += 1,
            CompressOutcome::CacheHit => summary.cache_hits += 1,
            CompressOutcome::Skipped(reason) => summary.skipped.push((idx, reason)),
        }
    }

    summary.duration_ms = start.elapsed().as_millis() as u64;
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversations::ask::HitInfo;
    use crate::conversations::backend::mock::MockBackend;
    use crate::conversations::backend::{
        ChatBackend, ChatRequest, ChatResponse, ChatStream, Usage,
    };
    use std::time::Duration;

    fn long_hit(n_sentences: usize) -> ResolvedHit {
        let snippet = (0..n_sentences)
            .map(|i| format!("Hit body fact {i} with some supporting narrative text."))
            .collect::<Vec<_>>()
            .join(" ");
        ResolvedHit {
            layer: 0,
            info: HitInfo {
                layer: 0,
                source: "cc".into(),
                conv_id: "c1".into(),
                date: chrono::NaiveDate::from_ymd_opt(2026, 4, 22).unwrap(),
                score: 0.9,
            },
            snippet,
            line_hint: Some(1),
            span_index_in_summary: None,
            vector: None,
            compressed: None,
        }
    }

    fn ctx_backend<'a>(backend: &'a dyn ChatBackend, root: &'a str) -> AbstractiveCtx<'a> {
        AbstractiveCtx {
            backend,
            model: "qwen3:14b",
            timeout: Duration::from_millis(200),
            root_override: Some(root),
        }
    }

    /// Test-local backend that always sleeps before responding — used to
    /// exercise the `tokio::time::timeout` wrapper around `ctx.backend.generate`.
    /// MUR_ABSTRACTIVE_MOCK_FAIL=timeout fired only inside `OllamaClient::generate`,
    /// which is no longer on the call path now that `compress_hit` takes
    /// `&dyn ChatBackend`. Substituting a sleeping backend keeps coverage
    /// of the timeout branch trait-agnostic.
    struct SlowBackend {
        delay: Duration,
    }

    #[async_trait::async_trait]
    impl ChatBackend for SlowBackend {
        async fn generate(&self, _req: ChatRequest<'_>) -> anyhow::Result<ChatResponse> {
            tokio::time::sleep(self.delay).await;
            Ok(ChatResponse {
                served_model: None,
                text: "should never be returned".into(),
                truncated: false,
                usage: Usage {
                    input_tokens: 0,
                    output_tokens: 0,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                    provider: "slow",
                    model: "slow".into(),
                },
            })
        }
        async fn generate_stream(&self, _req: ChatRequest<'_>) -> anyhow::Result<ChatStream> {
            unimplemented!("not used by Stage 1b")
        }
        fn provider_name(&self) -> &'static str {
            "slow"
        }
    }

    /// Test-local backend that always returns Err — exercises the
    /// `Skipped(OLLAMA_ERR)` (now: backend-error) branch without depending on
    /// real network failure.
    struct ErrBackend;

    #[async_trait::async_trait]
    impl ChatBackend for ErrBackend {
        async fn generate(&self, _req: ChatRequest<'_>) -> anyhow::Result<ChatResponse> {
            Err(anyhow::anyhow!("synthetic backend failure"))
        }
        async fn generate_stream(&self, _req: ChatRequest<'_>) -> anyhow::Result<ChatStream> {
            unimplemented!("not used by Stage 1b")
        }
        fn provider_name(&self) -> &'static str {
            "err"
        }
    }

    /// Test-local wrapper that swaps the response payload returned by
    /// MockBackend so we can drive `Skipped(EMPTY)` and `Skipped(NOT_SHORTER)`
    /// branches without the global env-var dance the legacy Ollama mock used.
    struct PayloadBackend {
        payload: String,
    }

    #[async_trait::async_trait]
    impl ChatBackend for PayloadBackend {
        async fn generate(&self, req: ChatRequest<'_>) -> anyhow::Result<ChatResponse> {
            Ok(ChatResponse {
                served_model: None,
                text: self.payload.clone(),
                truncated: false,
                usage: Usage {
                    input_tokens: 0,
                    output_tokens: 0,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                    provider: "payload",
                    model: req.model.to_string(),
                },
            })
        }
        async fn generate_stream(&self, _req: ChatRequest<'_>) -> anyhow::Result<ChatStream> {
            unimplemented!("not used by Stage 1b")
        }
        fn provider_name(&self) -> &'static str {
            "payload"
        }
    }

    #[tokio::test]
    async fn compress_hit_via_chat_backend_mock_short_circuits_on_short_content() {
        let backend = MockBackend::new();
        let tmp = tempfile::tempdir().unwrap();
        let mut h = long_hit(1);
        h.snippet = "tiny".into();
        let outcome = compress_hit(
            &ctx_backend(&backend, tmp.path().to_str().unwrap()),
            &mut h,
            100,
        )
        .await;
        assert!(matches!(
            outcome,
            CompressOutcome::Skipped(skip_reason::TOO_SHORT)
        ));
    }

    #[tokio::test]
    async fn compress_hit_skips_when_content_too_short() {
        let backend = MockBackend::new();
        let tmp = tempfile::tempdir().unwrap();
        let mut h = long_hit(1);
        h.snippet = "tiny".into();
        let o = compress_hit(
            &ctx_backend(&backend, tmp.path().to_str().unwrap()),
            &mut h,
            128,
        )
        .await;
        assert_eq!(o, CompressOutcome::Skipped(skip_reason::TOO_SHORT));
    }

    #[tokio::test]
    async fn compress_hit_success_shortens_snippet_and_writes_cache() {
        let backend = MockBackend::new();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_str().unwrap();
        let mut h = long_hit(20); // ~1100 chars, way over MIN_CONTENT_CHARS
        let orig_len = h.snippet.len();
        let o = compress_hit(&ctx_backend(&backend, root), &mut h, 128).await;
        assert_eq!(o, CompressOutcome::Compressed);
        assert!(h.snippet.len() < orig_len, "mock summary must be shorter");
        assert_eq!(h.compressed, Some(super::super::Compression::Abstractive));
        // Cache entry should exist.
        let key = cache::cache_key("qwen3:14b", 128, &long_hit(20).snippet);
        let cached = cache::cache_get(&key, Some(root));
        assert_eq!(cached.as_deref(), Some(h.snippet.as_str()));
    }

    #[tokio::test]
    async fn compress_hit_cache_hit_on_second_call_skips_llm() {
        let backend = MockBackend::new();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_str().unwrap();
        let mut h1 = long_hit(20);
        compress_hit(&ctx_backend(&backend, root), &mut h1, 128).await;
        let mut h2 = long_hit(20);
        let o = compress_hit(&ctx_backend(&backend, root), &mut h2, 128).await;
        assert_eq!(o, CompressOutcome::CacheHit);
        assert_eq!(h2.snippet, h1.snippet);
        assert_eq!(h2.compressed, Some(super::super::Compression::Abstractive));
    }

    #[tokio::test]
    async fn compress_hit_respects_timeout() {
        // SlowBackend sleeps 10s; ctx.timeout is 100ms → timeout MUST fire.
        let backend = SlowBackend {
            delay: Duration::from_secs(10),
        };
        let tmp = tempfile::tempdir().unwrap();
        let mut h = long_hit(20);
        let o = compress_hit(
            &AbstractiveCtx {
                backend: &backend,
                model: "qwen3:14b",
                timeout: Duration::from_millis(100),
                root_override: Some(tmp.path().to_str().unwrap()),
            },
            &mut h,
            128,
        )
        .await;
        assert_eq!(o, CompressOutcome::Skipped(skip_reason::TIMEOUT));
    }

    #[tokio::test]
    async fn compress_hit_skips_on_backend_error() {
        let backend = ErrBackend;
        let tmp = tempfile::tempdir().unwrap();
        let mut h = long_hit(20);
        let o = compress_hit(
            &ctx_backend(&backend, tmp.path().to_str().unwrap()),
            &mut h,
            128,
        )
        .await;
        // Constant name preserved for backwards-compat JSON output.
        assert_eq!(o, CompressOutcome::Skipped(skip_reason::OLLAMA_ERR));
    }

    #[tokio::test]
    async fn compress_hit_skips_on_empty_response() {
        let backend = PayloadBackend {
            payload: String::new(),
        };
        let tmp = tempfile::tempdir().unwrap();
        let mut h = long_hit(20);
        let o = compress_hit(
            &ctx_backend(&backend, tmp.path().to_str().unwrap()),
            &mut h,
            128,
        )
        .await;
        assert_eq!(o, CompressOutcome::Skipped(skip_reason::EMPTY));
    }

    #[tokio::test]
    async fn compress_hit_skips_when_not_shorter() {
        // Build a payload that is strictly longer than the snippet so the
        // not-shorter validator fires.
        let h_template = long_hit(20);
        let backend = PayloadBackend {
            payload: format!("{} extra padding to force NOT_SHORTER", h_template.snippet),
        };
        let tmp = tempfile::tempdir().unwrap();
        let mut h = long_hit(20);
        let o = compress_hit(
            &ctx_backend(&backend, tmp.path().to_str().unwrap()),
            &mut h,
            128,
        )
        .await;
        assert_eq!(o, CompressOutcome::Skipped(skip_reason::NOT_SHORTER));
    }

    #[tokio::test]
    async fn run_stage_1b_early_exits_when_fit_after_two_hits() {
        let backend = MockBackend::new();
        let tmp = tempfile::tempdir().unwrap();
        // 5 hits; budget just tight enough that 1-2 compressions fit it (exact count
        // depends on the mock response size). The assertion only requires 1 ≤ processed < 5.
        let mut hits: Vec<ResolvedHit> = (0..5).map(|_| long_hit(20)).collect();
        let orig_total: usize = hits.iter().map(|h| h.snippet.len()).sum();
        let max_context_chars = orig_total - 200; // force overflow on char-ish metric
        let summary = run_stage_1b(
            &ctx_backend(&backend, tmp.path().to_str().unwrap()),
            &mut hits,
            orig_total,
            max_context_chars,
            |hs| hs.iter().map(|h| h.snippet.len()).sum::<usize>(),
        )
        .await;
        assert!(
            summary.processed >= 1,
            "at least one hit must be touched; got {}",
            summary.processed
        );
        assert!(
            summary.processed < 5,
            "early-exit should prevent touching all 5; got {}",
            summary.processed
        );
    }

    #[tokio::test]
    async fn run_stage_1b_largest_first_order() {
        let backend = MockBackend::new();
        let tmp = tempfile::tempdir().unwrap();
        let mut hits = vec![long_hit(5), long_hit(30), long_hit(10)];
        let big_idx_before = 1; // middle hit is the largest
        let orig_big_len = hits[big_idx_before].snippet.len();
        let orig_total: usize = hits.iter().map(|h| h.snippet.len()).sum();
        // Budget forces at least one compression; largest hit must be the one touched
        // first regardless of total count.
        let max_context_chars = orig_total - (orig_big_len / 3);
        let summary = run_stage_1b(
            &ctx_backend(&backend, tmp.path().to_str().unwrap()),
            &mut hits,
            orig_total,
            max_context_chars,
            |hs| hs.iter().map(|h| h.snippet.len()).sum::<usize>(),
        )
        .await;
        assert!(summary.compressed_count >= 1);
        // The largest hit should have shrunk.
        assert!(
            hits[big_idx_before].snippet.len() < orig_big_len,
            "largest-first: biggest hit should be touched first"
        );
        assert_eq!(
            hits[big_idx_before].compressed,
            Some(super::super::Compression::Abstractive)
        );
    }

    #[tokio::test]
    async fn run_stage_1b_noop_when_already_fits() {
        let backend = MockBackend::new();
        let tmp = tempfile::tempdir().unwrap();
        let mut hits = vec![long_hit(5)];
        let orig_total: usize = hits.iter().map(|h| h.snippet.len()).sum();
        let summary = run_stage_1b(
            &ctx_backend(&backend, tmp.path().to_str().unwrap()),
            &mut hits,
            orig_total,
            orig_total + 10_000, // huge budget → no overshoot
            |hs| hs.iter().map(|h| h.snippet.len()).sum::<usize>(),
        )
        .await;
        assert_eq!(summary.processed, 0);
        assert_eq!(summary.compressed_count, 0);
    }

    /// H3 follow-up (Phase 3.5 review): hits already compressed by Stage 1's
    /// heuristic extractive pass must be skipped by Stage 1b with the
    /// `ALREADY_COMPRESSED` reason — re-summarising an extract via LLM
    /// compounds information loss without justifying the latency.
    #[tokio::test]
    async fn run_stage_1b_skips_heuristic_compressed_hits() {
        let backend = MockBackend::new();
        let tmp = tempfile::tempdir().unwrap();
        let mut hits = vec![long_hit(30), long_hit(30)];
        // Mark the first (largest) hit as already compressed by Stage 1.
        hits[0].compressed = Some(super::super::Compression::Heuristic);
        let orig_snippet_0 = hits[0].snippet.clone();
        let orig_total: usize = hits.iter().map(|h| h.snippet.len()).sum();
        let max_context_chars = orig_total / 2; // force overshoot → Stage 1b runs

        let summary = run_stage_1b(
            &ctx_backend(&backend, tmp.path().to_str().unwrap()),
            &mut hits,
            orig_total,
            max_context_chars,
            |hs| hs.iter().map(|h| h.snippet.len()).sum::<usize>(),
        )
        .await;

        // Heuristic-marked hit should have been skipped, not compressed.
        assert!(
            summary
                .skipped
                .iter()
                .any(|(idx, reason)| *idx == 0 && *reason == skip_reason::ALREADY_COMPRESSED),
            "hit 0 should be ALREADY_COMPRESSED; got skipped={:?}",
            summary.skipped
        );
        // Its snippet + provenance flag are untouched.
        assert_eq!(
            hits[0].snippet, orig_snippet_0,
            "heuristic-compressed hit snippet must be preserved"
        );
        assert_eq!(
            hits[0].compressed,
            Some(super::super::Compression::Heuristic),
            "heuristic-compressed hit flag must be preserved"
        );
    }

    /// H2 follow-up (Phase 3.5 review): an invalid cache entry (empty /
    /// not-shorter) must be evicted during the fallback-to-fresh-call path,
    /// so a subsequent run with the same key doesn't keep reading-and-
    /// discarding the same bad entry every time.
    #[tokio::test]
    async fn compress_hit_evicts_invalid_cache_entry_then_regenerates() {
        let backend = MockBackend::new();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_str().unwrap();

        // Seed the cache with an INVALID (empty) entry keyed to the hit we're
        // about to compress.
        let mut h = long_hit(20);
        let target = 128usize.max(MIN_TARGET_TOKENS_PER_HIT);
        let key = cache::cache_key("qwen3:14b", target, &h.snippet);
        cache::cache_put(&key, "", Some(root)).unwrap();
        let bad_path = cache::cache_dir(Some(root)).join(format!("{key}.txt"));
        assert!(bad_path.exists(), "precondition: bad cache entry seeded");

        // Compress — the bad entry should be evicted, and the fresh LLM call
        // should produce a new valid cache entry.
        let outcome = compress_hit(&ctx_backend(&backend, root), &mut h, target).await;
        assert_eq!(
            outcome,
            CompressOutcome::Compressed,
            "fresh call should succeed after evicting bad entry"
        );

        // The cache file now holds the mock's summary (non-empty,
        // strictly shorter than the original).
        let reloaded = std::fs::read_to_string(&bad_path).unwrap();
        assert!(
            !reloaded.is_empty(),
            "cache entry was re-populated with valid content"
        );
    }

    /// H1 follow-up (Phase 3.5 review): the `measure_tokens` callback is
    /// invoked at least once per loop iteration so Stage 1b's exit decision
    /// uses ground-truth prompt size, not a drifting per-hit delta proxy.
    #[tokio::test]
    async fn run_stage_1b_calls_measure_tokens_each_iteration() {
        use std::cell::Cell;
        let backend = MockBackend::new();
        let tmp = tempfile::tempdir().unwrap();
        let mut hits: Vec<ResolvedHit> = (0..3).map(|_| long_hit(30)).collect();
        let orig_total: usize = hits.iter().map(|h| h.snippet.len()).sum();
        // Report a static (unrealistically high) cur via the closure so Stage
        // 1b never early-exits on ground-truth — it iterates through all 3 hits.
        let calls = Cell::new(0usize);
        let synthetic_cur = orig_total * 10;
        let summary = run_stage_1b(
            &ctx_backend(&backend, tmp.path().to_str().unwrap()),
            &mut hits,
            orig_total * 10,
            orig_total,
            |_hs| {
                calls.set(calls.get() + 1);
                synthetic_cur
            },
        )
        .await;

        assert_eq!(
            calls.get(),
            3,
            "measure_tokens must be called once per iteration (expected 3 for 3 hits); got {}",
            calls.get()
        );
        assert_eq!(summary.processed, 3);
    }
}
