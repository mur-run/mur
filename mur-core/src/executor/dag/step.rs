use super::*;
use crate::run_status::StepAttempt;
use mur_common::hitl::asked::{Asked, STEP_COMMAND_TOOL, STEP_INTENT_TOOL};
#[cfg(feature = "cli")]
use mur_common::hitl::shown::inline;

// ── Step execution ──────────────────────────────────────────────────────────

pub(super) struct StepResult {
    pub(super) exit_code: i32,
    pub(super) output_text: String,
    pub(super) duration_ms: u64,
    pub(super) failed_step: Option<String>,
    pub(super) success: bool,
    /// The step did not run and did not fail: it is waiting on a human. Kept
    /// distinct from `success` because a blocked step must neither trigger
    /// `on_failure` handling nor let dependents proceed as if it had run.
    pub(super) blocked: bool,
    /// The kill-switch halted this step (#2036): it never started, or its
    /// member turn was cancelled. Like `blocked`, never a failure to act on.
    pub(super) stopped: bool,
    /// The kill-switch tripped mid-turn but the member refused (or never got)
    /// `tasks/cancel` (#2503): its turn may still be running and billing, so
    /// the step failed AND the run must not end as a clean `Stopped`. Set only
    /// from `DelegateDial::CancelRefused`, or during a stop from a failed dial
    /// whose late-usage recovery could not confirm the turn stopped (#2590);
    /// never from error text.
    pub(super) cancel_refused: bool,
    /// Real LLM tokens this step consumed, input and output kept apart so a
    /// cost guard can price each side at its own rate — non-zero only for
    /// delegate steps, read from the specialist's `Task.usage`. Its total is
    /// summed into the run's `PipelineOutput.tokens_used`.
    pub(super) usage: TokenUsage,
}

// ── Channel emit helper ─────────────────────────────────────────────────────

/// Fire-and-forget: open the channel, append one System event SIGNED by the
/// router (`"mur"`, falling back to unsigned when no identity), ignore errors.
pub(super) fn emit_channel(
    mur_home: &Path,
    channel_id: &str,
    kind: mur_common::channel::EventKind,
    payload: serde_json::Value,
) {
    let _ = mur_channel::ChannelService::open(mur_home).and_then(|svc| {
        crate::channel_writer::append_as_writer(
            &svc,
            mur_home,
            channel_id,
            crate::channel_writer::Authorship::system(),
            kind,
            payload,
            None,
        )
    });
}

/// Per-step entry-point: wraps `execute_step_inner` with channel ToolCall/ToolResult events.
pub(super) async fn execute_step(
    step: &ProcedureStep,
    opts: &DagExecOptions<'_>,
    step_index: usize,
    attempt: &mut StepTry,
    mur_home: &Path,
) -> StepResult {
    let (attempt, dispatched) = (attempt.retry, &mut attempt.rerun);
    let start = std::time::Instant::now();
    let sid = step.id.clone().unwrap_or_else(|| step_index.to_string());
    let observer_agent = step.delegate_to.clone();
    // Display-only step lifecycle emit: MUST be cheap and MUST NOT panic
    // (plain Fn, never `?`'d — see `DagExecOptions.on_step` doc).
    // Which attempt this is; settled once the history is read (#2954).
    let current = std::sync::Mutex::new(StepAttempt::new(0, attempt, false));
    let emit = |kind: StepEventKind, usage: TokenUsage, error: Option<String>| {
        if let Some(cb) = &opts.on_step {
            cb(StepEvent {
                id: sid.clone(),
                agent: observer_agent.clone(),
                kind,
                usage,
                error,
                attempt: get_attempt(&current),
            });
        }
    };
    // Kill-switch at the step boundary (#2036): a step not yet started when
    // the operator stopped the run never starts — not even its Started event,
    // so `mur job status` does not show it running.
    if stop_requested(opts) {
        emit(
            StepEventKind::Stopped,
            TokenUsage::default(),
            Some(halted_reason_text(opts)),
        );
        return stopped_result(start.elapsed().as_millis() as u64);
    }
    // The channel this run already wrote, read once: the resume cursor and a
    // rerun's generation both come from it.
    let events = match load_history(mur_home, opts.channel_id.as_deref(), &sid, step) {
        Ok(events) => events,
        Err(failed) => {
            let reason = step_failure_reason(&failed);
            emit(StepEventKind::Started, TokenUsage::default(), None);
            emit(StepEventKind::Failed, TokenUsage::default(), reason);
            return *failed;
        }
    };
    // #2954: the step's latest recorded result in this run — the resume
    // cursor's only evidence that it is done.
    let latest = step_latest_result(&events, opts, &sid, step);
    // A retry runs under its dispatch's generation, handed over rather than
    // re-read: the failed attempt's row may never have been written.
    let rerun = *dispatched.get_or_insert_with(|| rerun_generation(&events, opts, &sid, latest));
    set_attempt(&current, StepAttempt::new(rerun, attempt, false));
    // A retry of a step `--rerun` did not name is refused like its first
    // attempt was: only the named steps may run (#2954).
    if attempt > 0 && excluded_by_rerun(opts, &sid) {
        let failed = rerun_refusal(opts, &sid, step);
        emit(StepEventKind::Started, TokenUsage::default(), None);
        emit(
            StepEventKind::Failed,
            TokenUsage::default(),
            step_failure_reason(&failed),
        );
        return *failed;
    }
    // Retries reuse (run_id, step_id); without an attempt discriminator a
    // succeeding retry's events collide with the failed attempt's idem keys and
    // are dropped by the dedup-aware writer. attempt 0 of the original
    // dispatch keeps the original keys (back-compat with already-recorded
    // events + the resume cursor).
    let key = |base: &str| {
        let mut k = base.to_string();
        if rerun > 0 {
            k.push_str(&format!("#r{rerun}"));
        }
        if attempt > 0 {
            k.push_str(&format!("#a{attempt}"));
        }
        k
    };

    // The id is the workflow author's text: it must not redraw the terminal.
    let shown_sid = inline(&sid);

    // ── Resume cursor (v3c): skip steps whose ToolResult is already recorded;
    // a step `--rerun` did not name never runs (#2954) ──
    if attempt == 0
        && rerun == 0
        && let Some(kept) = kept_output(&events, opts, &sid, step, latest)
    {
        let (output_text, warning) = match kept {
            Ok(kept) => kept,
            Err(failed) => {
                let reason = step_failure_reason(&failed);
                emit(StepEventKind::Started, TokenUsage::default(), None);
                emit(StepEventKind::Failed, TokenUsage::default(), reason);
                return *failed;
            }
        };
        eprintln!("  Step {shown_sid}: already completed (resume) — skipping");
        // #2954: hand the recorded output on, or dependents run blind.
        if let Some(warning) = warning {
            eprintln!("  warning: {}", inline(&warning));
        }
        let generation = latest.map_or(0, recorded_rerun);
        set_attempt(&current, StepAttempt::new(generation, 0, true));
        emit(StepEventKind::Started, TokenUsage::default(), None);
        emit(StepEventKind::Done, TokenUsage::default(), None);
        return skipped_result(output_text);
    }

    // Only now is it known which attempt this is, so `Started` reports it
    // right while the step runs (#2954).
    emit(StepEventKind::Started, TokenUsage::default(), None);

    if rerun > 0 {
        eprintln!("  Step {shown_sid}: re-running (rerun {rerun}) — earlier results kept");
    }

    // ── Delegation (v3d-2): dial a specialist via `channel/delegate`; the
    // specialist runs the turn AND writes+signs its own reply Message ──
    if let (Some(target), Some(cid)) = (step.delegate_to.as_deref(), opts.channel_id.as_deref()) {
        return delegate::execute_delegation(
            step, opts, mur_home, &sid, target, cid, rerun, &key, &emit,
        )
        .await;
    }

    // Filled in before anyone is asked, and run as it was asked (#3318).
    let command = resolved_command(step, opts);
    let tool = if command.is_some() {
        STEP_COMMAND_TOOL
    } else {
        STEP_INTENT_TOOL
    };
    // A step with neither only has its description, so that is what a person
    // approves. The pin skips `description`; as the intent it is pinned.
    let intent = match step.intent.as_deref() {
        Some(i) if !i.trim().is_empty() => Some(i),
        given if command.is_some() => given,
        _ => Some(step.description.as_str()),
    };
    let input = serde_json::json!({
        "command": command,
        "intent": intent,
        "description": step.description,
    });
    let asked = Asked::new(tool, &input, &step.description);

    // ── Risk-tiered HITL gate (v3c) ──
    let tier = step.risk.or(if step.needs_approval {
        Some(mur_common::hitl::RiskTier::Destructive)
    } else {
        None
    });
    if let (Some(tier), Some(cid)) = (tier, opts.channel_id.as_deref()) {
        let req = crate::hitl::gate::ActionRequest {
            tier,
            tool_name: tool.into(),
            tool_input: input,
            step_or_call_id: sid.clone(),
            // The gate is only reached on the LOCAL path — delegate steps return
            // above — so the asker is the router itself, not the step's agent.
            agent_id: CONTROL_PLANE_AGENT.into(),
            summary: step.description.clone(),
        };
        let decision = crate::hitl::gate::gate(
            mur_home,
            cid,
            &req,
            &crate::hitl::gate::GatePolicy {
                yes: opts.yes,
                unanswered: opts.hitl_unanswered.unwrap_or_else(default_unanswered),
                auto_approve_tiers: opts.hitl_auto_approve_tiers.clone(),
            },
            None,
            Some(opts.run_id.as_str()),
        )
        .await
        .unwrap_or(crate::hitl::gate::GateDecision {
            allow: false,
            deferred: false,
            reason: "gate error".into(),
            action_hash: String::new(),
            hitl_id: None,
        });
        if decision.deferred {
            // Parked, not refused: the request is durable in the channel and
            // any surface can answer it later. Report blocked so the run stops
            // here without burning the wait window or failing work a human
            // never got to see.
            let answer =
                asked.answer_command(cid, decision.hitl_id.as_deref().unwrap_or("<hitl_id>"));
            let text = format!("{}\n{asked}\n{answer}", decision.reason);
            eprintln!("  Step {shown_sid}: {}", text.replace('\n', "\n    "));
            emit(StepEventKind::Blocked, TokenUsage::default(), None);
            return StepResult {
                exit_code: 0,
                output_text: decision.reason.clone(),
                duration_ms: start.elapsed().as_millis() as u64,
                failed_step: None,
                success: false,
                blocked: true,
                stopped: false,
                cancel_refused: false,
                usage: TokenUsage::default(),
            };
        }
        if !decision.allow {
            eprintln!(
                "  Step {shown_sid}: gate denied ({})",
                inline(&decision.reason)
            );
            emit(
                StepEventKind::Failed,
                TokenUsage::default(),
                Some(format!("hitl: {}", decision.reason)),
            );
            return StepResult {
                exit_code: 1,
                output_text: format!("hitl: {}", decision.reason),
                duration_ms: start.elapsed().as_millis() as u64,
                failed_step: Some(step.description.clone()),
                success: false,
                blocked: false,
                stopped: false,
                cancel_refused: false,
                usage: TokenUsage::default(),
            };
        }
        // Re-verify the pin at the execute boundary (fail-closed on drift).
        let now_hash =
            crate::hitl::pin::action_hash(tool, &req.tool_input, cid, &sid, CONTROL_PLANE_AGENT);
        if !decision.action_hash.is_empty() && now_hash != decision.action_hash {
            eprintln!("  Step {shown_sid}: hitl_drift at execute boundary — refusing");
            emit(
                StepEventKind::Failed,
                TokenUsage::default(),
                Some("hitl_drift".into()),
            );
            return StepResult {
                exit_code: 1,
                output_text: "hitl_drift".into(),
                duration_ms: start.elapsed().as_millis() as u64,
                failed_step: Some(step.description.clone()),
                success: false,
                blocked: false,
                stopped: false,
                cancel_refused: false,
                usage: TokenUsage::default(),
            };
        }
    } else if step.needs_approval {
        // No channel: legacy TTY/--yes approval (unchanged behavior).
        let approved = if opts.yes {
            true
        } else if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            eprintln!("{asked}");
            #[cfg(feature = "cli")]
            {
                asked.action.is_some()
                    && dialoguer::Confirm::new()
                        .with_prompt(format!("Step {shown_sid}: run this?"))
                        .default(true)
                        .interact()
                        .unwrap_or(false)
            }
            #[cfg(not(feature = "cli"))]
            false
        } else {
            false
        };
        if !approved {
            // NOT success. Reporting an unapproved step as done let every
            // dependent run on a prerequisite that never happened, and the run
            // as a whole reported success — the same silent-skip-as-success
            // shape the audit found elsewhere. Unattended (no TTY) it is
            // blocked; interactively it is a refusal the human just gave.
            let refused = std::io::IsTerminal::is_terminal(&std::io::stdin());
            eprintln!(
                "  Step {shown_sid}: needs_approval and {} — not run. Re-run interactively, or with `--yes` to auto-approve.",
                if refused { "declined" } else { "nobody to ask" }
            );
            emit(
                if refused {
                    StepEventKind::Failed
                } else {
                    StepEventKind::Blocked
                },
                TokenUsage::default(),
                refused.then(|| "needs_approval: declined".to_string()),
            );
            return StepResult {
                exit_code: if refused { 1 } else { 0 },
                output_text: "needs_approval: not approved".into(),
                duration_ms: 0,
                failed_step: refused.then(|| step.description.clone()),
                success: false,
                blocked: !refused,
                stopped: false,
                cancel_refused: false,
                usage: TokenUsage::default(),
            };
        }
    }

    // Guard ToolCall against spurious emit on delegation steps (belt+suspenders
    // in case delegate_to is set but channel_id is None — the branch above
    // handles the channel case; this ensures local runs stay clean too).
    if let (Some(cid), true) = (opts.channel_id.as_deref(), step.delegate_to.is_none()) {
        emit_channel(
            mur_home,
            cid,
            mur_common::channel::EventKind::ToolCall,
            serde_json::json!({
                "step_id": sid,
                "description": step.description,
                "command": step.command,
                "tool": step.tool,
            }),
        );
    }

    let result = execute_step_inner(step, command, opts, step_index).await;

    if let Some(cid) = opts.channel_id.as_deref() {
        // Use the deterministic idem_key so the resume cursor can match this row.
        let result_key = idem_key(cid, &opts.run_id, &sid, &key("result"));
        let row = ResultRow {
            sid: &sid,
            run_id: &opts.run_id,
            rerun,
            delegation: None,
        };
        append_result(mur_home, cid, result_key, &row, &result);
    }

    if result.success && is_undelegated(step, opts) {
        emit(
            StepEventKind::Skipped,
            TokenUsage::default(),
            Some(UNDELEGATED_REASON.into()),
        );
    } else {
        emit(
            if result.success {
                StepEventKind::Done
            } else {
                StepEventKind::Failed
            },
            result.usage.clone(),
            step_failure_reason(&result),
        );
    }

    result
}

/// Recorded on a step that [`is_undelegated`]: the reason `mur job status`
/// and `mur_job_status` print under its `skipped` row.
pub(super) const UNDELEGATED_REASON: &str =
    "not delegated: run has no channel (re-run with --channel-new or --channel <id>)";

/// A `delegate_to` step with no command, run without a channel: it falls
/// through to intent mode, prints its description and calls no member. It
/// still reports success (a preview is legitimate), but the record must not
/// say `done` for work nobody did (#1613).
pub(super) fn is_undelegated(step: &ProcedureStep, opts: &DagExecOptions<'_>) -> bool {
    step.delegate_to.is_some() && opts.channel_id.is_none() && step.command.is_none()
}

/// The result of a step the kill-switch halted. Exit 0 and not a success: it
/// neither ran to completion nor failed, so it must trigger no `on_failure`
/// handling and feed no dependent.
pub(super) fn stopped_result(duration_ms: u64) -> StepResult {
    StepResult {
        exit_code: 0,
        output_text: String::new(),
        duration_ms,
        failed_step: None,
        success: false,
        blocked: false,
        stopped: true,
        cancel_refused: false,
        usage: TokenUsage::default(),
    }
}
