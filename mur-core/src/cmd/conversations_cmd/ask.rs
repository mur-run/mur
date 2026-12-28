//! `mur conversations compact` and `mur ask` handlers.

use super::*;

pub struct CompactArgs {
    pub date: Option<String>,
    pub since: Option<String>,
    pub force: bool,
    pub if_stale: bool,
    pub max_days: Option<u32>,
    pub extractive_only: bool,
    pub debug_prompt: bool,
    pub skip_rollups: bool,
}

pub struct AskArgs {
    pub question: Option<String>, // was String; now Option because --show-session has no question
    pub src: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub k: usize,
    pub model: Option<String>,
    pub min_score: Option<f64>,
    pub json: bool,
    pub no_escalate: bool,
    pub debug_prompt: bool,
    pub strict_citations: bool,
    pub continue_flag: bool,
    /// Explicit new-session flag. Default is to archive + start fresh, so this
    /// is only meaningful as a clap `conflicts_with = "continue_flag"` signal.
    #[allow(dead_code)]
    pub new_flag: bool,
    pub show_session: bool,
    /// Phase 3.5.1: disable Stage 1b for this invocation (overrides
    /// `conversations.ask.summarize_hits_enabled`).
    pub no_summarize: bool,
    /// Phase 3.5.1: override the Stage 1b model for this invocation (overrides
    /// `conversations.ask.summarize_model`). `None` means "use config value, or
    /// fall back to `ask.model` per the resolver below".
    pub summarize_model: Option<String>,
}

pub async fn cmd_conversations_compact(args: CompactArgs) -> Result<()> {
    use crate::conversations::summarize;
    use chrono::NaiveDate;

    let config = crate::store::config::load_config().unwrap_or_default();
    let mut cfg = config.conversations.compact.clone();

    if args.extractive_only {
        // Crude guard rail: no abstractive model.
        let mut blanked = cfg.effective_abstractive_backend(&config.llm);
        blanked.model = String::new();
        cfg.abstractive_backend = Some(blanked);
    }
    if args.debug_prompt {
        eprintln!("(debug_prompt not yet wired to individual stages; enabling in Phase 2C)");
    }

    // Note: single-day compact via --date does NOT cascade into the rollup
    // sweep (one day can't close a week). To trigger rollups after a targeted
    // backfill, re-run `mur conversations compact` with no --date, or run
    // `mur conversations rollup --all-missing` explicitly.
    if let Some(d) = args.date {
        let date = NaiveDate::parse_from_str(&d, "%Y-%m-%d")?;
        let force = args.force || args.if_stale;
        let r = summarize::compact_day(date, force, &cfg, &config.llm, None).await?;
        println!(
            "{date}: {:?} ({} spans, {}ms)",
            r.outcome, r.extractive_spans, r.duration_ms
        );
        return Ok(());
    }

    let since = args
        .since
        .as_deref()
        .map(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d"))
        .transpose()?;

    let report = summarize::compact_missing(
        &cfg,
        &config.llm,
        since,
        args.if_stale,
        args.force,
        args.max_days,
        None,
    )
    .await?;

    if report.day_reports.is_empty() {
        println!("(nothing to compact)");
        return Ok(());
    }
    for r in &report.day_reports {
        println!(
            "  {} {:?} ({} spans, {}ms)",
            r.date, r.outcome, r.extractive_spans, r.duration_ms
        );
    }
    println!(
        "done: {} ok, {} failed, {} skipped",
        report.ok, report.err, report.skipped
    );

    // Phase 3.2: cascade into rollups unless explicitly suppressed.
    if !args.skip_rollups {
        let rollup_cfg = config.conversations.rollup.clone();
        if rollup_cfg.enabled {
            println!("\nrollup sweep:");
            let sweep = crate::conversations::summarize::rollup::rollup_missing(
                &rollup_cfg,
                &config.llm,
                crate::conversations::summarize::rollup::RollupKinds::All,
                None,
                None,
                None,
            )
            .await?;
            for r in &sweep.reports {
                println!("  {} {:?} ({}ms)", r.window, r.outcome, r.duration_ms);
            }
            println!(
                "done: {} week ok / {} week err / {} week skipped; {} month ok / {} month err / {} month skipped",
                sweep.week_ok,
                sweep.week_err,
                sweep.week_skipped,
                sweep.month_ok,
                sweep.month_err,
                sweep.month_skipped,
            );
        }
    }

    Ok(())
}

/// Phase 3.5.1 — collapse CLI summarize flags + AskConfig defaults into the
/// effective `(summarize_enabled, summarize_model)` pair fed to `AskRequest`.
///
/// Precedence: CLI flag > config > hardcoded default (handled upstream by
/// `AskConfig::default`). clap rejects `--no-summarize` + `--summarize-model`
/// together at parse time (see `conflicts_with` in `main.rs`), so the
/// combination is unreachable here.
pub(crate) fn resolve_summarize(
    no_summarize: bool,
    cli_model: Option<&str>,
    cfg_enabled: bool,
    cfg_model: Option<&str>,
) -> (bool, Option<String>) {
    let enabled = !no_summarize && cfg_enabled;
    let model = cli_model
        .map(|s| s.to_string())
        .or_else(|| cfg_model.map(|s| s.to_string()));
    (enabled, model)
}

pub async fn cmd_ask(args: AskArgs) -> Result<()> {
    use crate::conversations::ask;
    use chrono::{NaiveDate, Utc};
    use futures::StreamExt;
    use std::io::Write;

    let cfg = crate::store::config::load_config().unwrap_or_default();
    let ask_cfg = cfg.conversations.ask.clone();
    let history_retain = cfg.conversations.compact.history_retain;
    let history_turns = ask_cfg.continue_history_turns;
    let effective = ask_cfg.effective_backend(&cfg.llm);

    // --show-session path: no LLM calls, early return
    if args.show_session {
        return cmd_ask_show_session(None);
    }

    let question = match args.question.clone() {
        Some(q) => q,
        None => {
            anyhow::bail!("question is required (or use --show-session to inspect current session)")
        }
    };

    // Session management
    let mut session = if args.continue_flag {
        let s = ask::session::SessionStore::load_latest(None)?;
        if s.turns.is_empty() {
            anyhow::bail!("no prior session; run without --continue to start a new one");
        }
        s
    } else {
        ask::session::SessionStore::archive_and_new(None, history_retain)?
    };

    // Rewriter call (only if continuing + we have prior turns).
    // Separate shorter timeout (ask_cfg.rewriter_timeout_secs, default 8s)
    // so a slow/unreachable Ollama doesn't burn the full generate budget
    // before the user sees a response — we fall back to the raw question
    // on timeout. The main generation path still uses its own client with
    // the full ask_cfg.timeout_secs budget (plumbed via ask_stream).
    let prior_slice = session.last_n(history_turns);
    let model = args
        .model
        .clone()
        .unwrap_or_else(|| effective.model.clone());
    let rewriter_backend = crate::conversations::backend::factory::build_for_stage(
        &ask_cfg.effective_rewriter_backend(&cfg.llm),
        "rewriter",
    )?;
    let rewrite = ask::rewriter::rewrite(
        rewriter_backend.as_ref(),
        &model,
        ask::rewriter::RewriteInput {
            prior_turns: prior_slice,
            raw_question: &question,
        },
    )
    .await;
    let retrieval_query = rewrite.rewritten.clone();
    let rewriter_status = rewrite.status;

    // Build AskRequest
    let sources = args.src.as_deref().map(parse_sources).unwrap_or_default();
    let filters = ask::Filters {
        source: sources,
        since: args
            .since
            .as_deref()
            .map(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d"))
            .transpose()?,
        until: args
            .until
            .as_deref()
            .map(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d"))
            .transpose()?,
        min_score: args.min_score.unwrap_or(ask_cfg.min_score),
    };
    let (effective_summarize_enabled, effective_summarize_model) = resolve_summarize(
        args.no_summarize,
        args.summarize_model.as_deref(),
        ask_cfg.summarize_hits_enabled,
        ask_cfg.summarize_model.as_deref(),
    );
    // Build the answer-streaming backend via factory, honoring the per-stage
    // `ask.backend` override. effective_backend() bakes ask.timeout_secs into
    // the resolved BackendConfig (see I2 fix in P3 task 1) so factory's 120s
    // default doesn't override the user's per-call budget.
    //
    // P3 task 8: build TWO backends (Stage 1b + answer stream) from the same
    // BackendConfig but tag them differently for telemetry — cost-report
    // breaks down spend by stage.
    let stage1b_backend =
        crate::conversations::backend::factory::build_for_stage(&effective, "ask.compress_hit")?;
    let answer_backend =
        crate::conversations::backend::factory::build_for_stage(&effective, "ask.generate")?;
    let req = ask::AskRequest {
        question: question.clone(),
        filters,
        k_summary: args.k,
        k_raw: args.k * 2,
        escalation_threshold: ask_cfg.escalation_threshold,
        mmr_threshold: ask_cfg.mmr_threshold,
        model,
        endpoint: effective.endpoint.clone().unwrap_or_default(),
        format: if args.json {
            ask::Format::Json
        } else {
            ask::Format::Plain
        },
        max_context_tokens: ask_cfg.max_context_tokens as usize,
        response_tokens: ask_cfg.response_tokens as usize,
        timeout: std::time::Duration::from_secs(ask_cfg.timeout_secs as u64),
        no_escalate: args.no_escalate,
        debug_prompt: args.debug_prompt,
        strict_citations: args.strict_citations,
        prior_turns: prior_slice.to_vec(),
        retrieval_query,
        rewriter_status,
        compress_enabled: ask_cfg.compress_hits_enabled,
        summarize_enabled: effective_summarize_enabled,
        summarize_model: effective_summarize_model,
        answer_backend: Some(answer_backend),
        stage1b_backend: Some(stage1b_backend),
    };

    // Generate + collect response
    // streaming_error is set if the streaming branch sees an AskEvent::Error
    // *or* the JSON branch's `ask::ask` call returns Err. In either case the
    // error is surfaced after persistence so degraded turns still write to
    // the JSONL — mirroring the streaming fix in PR #15.
    let mut streaming_error: Option<String> = None;
    let resp = if args.json {
        match ask::ask(req, None).await {
            Ok(r) => {
                println!("{}", serde_json::to_string_pretty(&r)?);
                r
            }
            Err(e) => {
                streaming_error = Some(e.to_string());
                // Build a degraded AskResponse so the turn still persists with
                // the question + rewriter context. answer/hits/citations are
                // empty; degraded_to_mode_b is true so --show-session and
                // downstream analytics can count it.
                ask::AskResponse {
                    answer: String::new(),
                    citations: Vec::new(),
                    hits_used: Vec::new(),
                    degraded_to_mode_b: true,
                    truncated: false,
                    tokens_in: 0,
                    tokens_out: 0,
                    duration_ms: 0,
                    rewritten_question: match rewriter_status {
                        ask::session::RewriterStatus::Skipped => None,
                        _ => Some(rewrite.rewritten.clone()),
                    },
                    rewriter_status,
                    stage_1b: None,
                }
            }
        }
    } else {
        let mut stream = ask::ask_stream(req, None).await?;
        let mut answer = String::new();
        let mut citations = Vec::new();
        let mut hits_used = Vec::new();
        let mut degraded = false;
        let mut truncated = false;
        let mut tokens_in = 0;
        let mut tokens_out = 0;
        let mut duration = 0;
        let mut stage_1b_done: Option<crate::conversations::ask::abstractive::Stage1bStats> = None;
        // Phase 3.3 follow-up: capture (don't exit on) Error events so that
        // degraded turns under Ollama-unavailable still get persisted to the
        // session JSONL via append_turn below. The exit happens at the end
        // (after persist), preserving the original non-zero exit semantics.
        while let Some(evt) = stream.next().await {
            match evt? {
                ask::AskEvent::Token(t) => {
                    print!("{t}");
                    std::io::stdout().flush()?;
                    answer.push_str(&t);
                }
                ask::AskEvent::Citation(c) => citations.push(c),
                ask::AskEvent::HitInfo(h) => hits_used.push(h),
                ask::AskEvent::Done {
                    tokens_in: ti,
                    tokens_out: to,
                    degraded: d,
                    truncated: t,
                    duration_ms,
                    stage_1b: sb,
                } => {
                    tokens_in = ti;
                    tokens_out = to;
                    degraded = d;
                    truncated = t;
                    duration = duration_ms;
                    stage_1b_done = sb;
                }
                ask::AskEvent::Error(e) => {
                    streaming_error = Some(e);
                }
            }
        }
        println!();
        print!(
            "{}{}{}",
            crate::conversations::ask::format::render_truncated_note(truncated),
            crate::conversations::ask::format::render_citations_block(&citations),
            crate::conversations::ask::format::render_footer(&ask::AskResponse {
                answer: answer.clone(),
                citations: citations.clone(),
                hits_used: hits_used.clone(),
                degraded_to_mode_b: degraded,
                truncated,
                tokens_in,
                tokens_out,
                duration_ms: duration,
                rewritten_question: match rewriter_status {
                    ask::session::RewriterStatus::Skipped => None,
                    _ => Some(rewrite.rewritten.clone()),
                },
                rewriter_status,
                stage_1b: stage_1b_done.clone(),
            }),
        );
        ask::AskResponse {
            answer,
            citations,
            hits_used,
            degraded_to_mode_b: degraded,
            truncated,
            tokens_in,
            tokens_out,
            duration_ms: duration,
            rewritten_question: match rewriter_status {
                ask::session::RewriterStatus::Skipped => None,
                _ => Some(rewrite.rewritten.clone()),
            },
            rewriter_status,
            stage_1b: stage_1b_done,
        }
    };

    // Persist the turn
    let turn = ask::session::TurnRecord {
        v: 1,
        turn_id: session.next_turn_id(),
        ts: Utc::now(),
        question,
        rewritten_question: resp.rewritten_question.clone(),
        hits_used: resp.hits_used.clone(),
        answer: resp.answer.clone(),
        citations: resp.citations.clone(),
        degraded_to_mode_b: resp.degraded_to_mode_b,
        truncated: resp.truncated,
        rewriter_status: resp.rewriter_status,
        tokens_in: resp.tokens_in,
        tokens_out: resp.tokens_out,
        duration_ms: resp.duration_ms,
    };
    ask::session::SessionStore::append_turn(&mut session, turn)?;

    // Phase 3.3 follow-up: report streaming-path Error events AFTER the turn
    // has been persisted. Preserves the original `--continue`-after-failure UX
    // (user sees the error message + non-zero exit) while ensuring the session
    // JSONL has a record of the degraded turn.
    if let Some(e) = streaming_error {
        eprintln!("\nerror: {e}");
        std::process::exit(1);
    }

    Ok(())
}

/// `mur ask --show-session` handler. No LLM calls.
fn cmd_ask_show_session(root_override: Option<&str>) -> Result<()> {
    let session = crate::conversations::ask::session::SessionStore::load_latest(root_override)?;
    let path = crate::conversations::paths::ask_session_path(root_override);
    if session.turns.is_empty() {
        println!("session: {}", path.display());
        println!("no active session. run 'mur ask \"question\"' to start one.");
        return Ok(());
    }
    println!("session: {}", path.display());
    println!("turns: {}", session.turns.len());
    let last = session.turns.last().unwrap();
    let now = chrono::Utc::now();
    let delta = now.signed_duration_since(last.ts);
    let delta_str = humanize_duration(delta);
    println!("last turn: {} ({delta_str})", last.ts.to_rfc3339());
    let first = &session.turns[0];
    let first_q = truncate_chars_simple(&first.question, 80);
    println!("first question: \"{first_q}\"");
    let degraded = session
        .turns
        .iter()
        .filter(|t| {
            t.degraded_to_mode_b
                || t.rewriter_status
                    == crate::conversations::ask::session::RewriterStatus::FailedFellBackToRaw
        })
        .count();
    println!("degraded turns: {degraded}");
    Ok(())
}

fn humanize_duration(d: chrono::Duration) -> String {
    let secs = d.num_seconds();
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{} minutes ago", secs / 60)
    } else if secs < 86400 {
        format!("{} hours ago", secs / 3600)
    } else {
        format!("{} days ago", secs / 86400)
    }
}

fn truncate_chars_simple(s: &str, max: usize) -> String {
    let count = s.chars().count();
    if count <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect::<String>() + "…"
    }
}
