use super::*;

/// A delegation step (v3d-2): dial the specialist via `channel/delegate`; the
/// specialist runs the turn AND writes+signs its own reply Message. Moved out
/// of `execute_step` unchanged; `key` and `emit` are that function's closures.
#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_delegation(
    step: &ProcedureStep,
    opts: &DagExecOptions<'_>,
    mur_home: &Path,
    sid: &str,
    target: &str,
    cid: &str,
    rerun: u32,
    key: &impl Fn(&str) -> String,
    emit: &impl Fn(StepEventKind, TokenUsage, Option<String>),
) -> StepResult {
    let start = std::time::Instant::now();
    let canonical = crate::a2a_dial::canonicalize_agent_name(mur_home, target);
    let child_task_id = format!("ct-{}", uuid::Uuid::now_v7());
    // Each dispatch gets its own delegate/reply keys, discriminated by the
    // fresh child task id. `(run_id, step_id, attempt)` alone repeats when a
    // step is dispatched again under the same run (crash-rerun / resume of a
    // step with no recorded ToolResult): the dedup-aware writer would drop
    // the new Delegation and the specialist's new reply. The `result` key
    // stays deterministic so the resume cursor above still finds it.
    let deleg_key = idem_key(
        cid,
        &opts.run_id,
        sid,
        &format!("{}#{child_task_id}", key("delegate")),
    );
    let reply_key = idem_key(
        cid,
        &opts.run_id,
        sid,
        &format!("{}#{child_task_id}", key("reply")),
    );

    // Sub-goal text: explicit intent, else the step description.
    let goal_text = step
        .intent
        .clone()
        .unwrap_or_else(|| step.description.clone());

    // Record the delegation up front (System actor, deterministic key),
    // SIGNED by the router (v3d) via the single-sourced payload builder.
    // The goal snippet lets observers (fleet rail / followed-channel
    // milestones) show WHAT was delegated; clipped so one long step
    // description cannot bloat the append-only log.
    if let Ok(svc) = ChannelService::open(mur_home) {
        const DELEGATION_GOAL_SNIP: usize = 200;
        let goal_snip: String = goal_text.chars().take(DELEGATION_GOAL_SNIP).collect();
        let payload = mur_channel::service::delegation_payload(
            cid,
            &canonical,
            &child_task_id,
            Some(&goal_snip),
            opts.event_run_id(),
        );
        let _ = crate::channel_writer::append_as_writer(
            &svc,
            mur_home,
            cid,
            crate::channel_writer::Authorship::system(),
            mur_common::channel::EventKind::Delegation,
            payload,
            Some(deleg_key),
        );
    }
    eprintln!("  Step {sid}: delegate → {canonical}: {goal_text}");

    // v3d-2 (A2 "peer-writes-own"): delegate via the runtime's
    // `channel/delegate` method. The specialist runs the turn AND appends
    // its OWN signed `Agent{self}` reply Message to the channel, signed with
    // the deterministic `reply_key` as idempotency key. We no longer append
    // the reply on the router's behalf.
    //
    // NOTE: `dial_method` is non-streaming, so the v3c streaming HITL relay
    // (the on_hitl mirror closure) is intentionally dropped here. If the
    // specialist gates, it appends its own HitlRequest mirror; a lost
    // *interactive* streaming relay is acceptable for v3d-2 (FLAGGED).
    let params = build_channel_delegate_params(
        &goal_text,
        cid,
        &child_task_id,
        &reply_key,
        remaining_secs(opts.deadline_at, std::time::Instant::now()),
        &opts.needs,
        opts.cwd.as_deref(),
    );
    let watch = watch_signal(opts);
    let mut cancel_refused = false;
    let dial = match dial_delegate_watched(
        mur_home,
        &canonical,
        &child_task_id,
        params,
        watch.as_ref(),
    )
    .await
    {
        DelegateDial::Replied(r) => r,
        // #2503: the member refused (or never got) the cancel, so its turn
        // may still be running and billing. That is a failed step, not a
        // clean stop: route it through the failure path below (Note,
        // stderr, late-usage recovery, `Failed` event).
        DelegateDial::CancelRefused(error) => {
            cancel_refused = true;
            Err(anyhow::anyhow!(
                "stop requested but member {canonical} refused the tasks/cancel \
             (its turn may still be running): {error:#}"
            ))
        }
        DelegateDial::Stopped => {
            // Say so in the channel: the member's reply will never land,
            // and a reader should not wonder why the delegation dangles.
            if let Ok(svc) = ChannelService::open(mur_home) {
                let _ = crate::channel_writer::append_as_writer(
                    &svc,
                    mur_home,
                    cid,
                    crate::channel_writer::Authorship::system(),
                    mur_common::channel::EventKind::Note,
                    serde_json::json!({
                        "text": format!("delegate to {canonical} cancelled: {}", halted_reason_text(opts))
                    }),
                    None,
                );
            }
            let why = halted_reason_text(opts);
            eprintln!("  Step {sid}: delegate to {canonical} cancelled — {why}");
            emit(StepEventKind::Stopped, TokenUsage::default(), Some(why));
            return stopped_result(start.elapsed().as_millis() as u64);
        }
    };

    let result = match dial {
        Ok(task) => delegate_result(&task, &step.description, start.elapsed().as_millis() as u64),
        Err(e) => {
            // No reply text is attributed; record a failure Note + fail the
            // step so the DAG's on_failure (Abort/Skip/Retry) decides.
            if let Ok(svc) = ChannelService::open(mur_home) {
                let _ = crate::channel_writer::append_as_writer(
                    &svc,
                    mur_home,
                    cid,
                    crate::channel_writer::Authorship::system(),
                    mur_common::channel::EventKind::Note,
                    serde_json::json!({ "text": format!("delegate to {canonical} failed: {e:#}") }),
                    None,
                );
            }
            eprintln!("  Step {sid}: delegate to {canonical} failed: {e:#}");
            // The member may have run (and billed) the turn even though
            // its reply never reached us: ask it what the turn spent,
            // cancelling and waiting out a turn still running (#2090).
            let wait = super::late_usage::wait_budget(opts.deadline_at, std::time::Instant::now());
            let late = super::late_usage::recover_delegate_usage(
                mur_home,
                &canonical,
                &child_task_id,
                wait,
            )
            .await;
            // #2590: the dial can fail after the stop tripped but before
            // the poll sent the kill-switch cancel. Unless recovery saw
            // the turn end or the member accept the cancel — a refused
            // cancel, an unreachable member — nothing shows it stopped:
            // the dial's error stands, as for a refused kill-switch cancel.
            if late.unconfirmed && interrupt_requested(opts) {
                cancel_refused = true;
            }
            let usage = match late.spend {
                super::late_usage::Recovered::Known(u) => u,
                super::late_usage::Recovered::Unknown(why) => {
                    let text = format!(
                        "delegate to {canonical}: spend unknown — {why}; this step is counted as \
                         zero toward cost_usd"
                    );
                    if let Ok(svc) = ChannelService::open(mur_home) {
                        let _ = crate::channel_writer::append_as_writer(
                            &svc,
                            mur_home,
                            cid,
                            crate::channel_writer::Authorship::system(),
                            mur_common::channel::EventKind::Note,
                            serde_json::json!({ "text": text }),
                            None,
                        );
                    }
                    eprintln!("  ⚠ Step {sid}: {text}");
                    TokenUsage::default()
                }
            };
            StepResult {
                exit_code: 1,
                output_text: format!("delegate failed: {e}"),
                duration_ms: start.elapsed().as_millis() as u64,
                failed_step: Some(step.description.clone()),
                success: false,
                blocked: false,
                stopped: false,
                cancel_refused,
                usage,
            }
        }
    };
    // #2954: a delegation records its result like any step, or the resume
    // cursor never sees it done and re-dispatches (and re-bills) it. The
    // key carries the child task id: a failed dispatch's row must not
    // shadow a later dispatch of the same step that succeeds.
    let row = ResultRow {
        sid,
        run_id: &opts.run_id,
        rerun,
        delegation: Some(Delegated {
            member: &canonical,
            child_task_id: &child_task_id,
        }),
    };
    let result_key = idem_key(
        cid,
        &opts.run_id,
        sid,
        &format!("{}#{child_task_id}", key("result")),
    );
    append_result(mur_home, cid, result_key, &row, &result);
    emit(
        if result.success {
            StepEventKind::Done
        } else {
            StepEventKind::Failed
        },
        result.usage.clone(),
        step_failure_reason(&result),
    );
    result
}
