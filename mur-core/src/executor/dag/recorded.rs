//! What a run already recorded for a step on its channel, and how a step
//! records its own result (#2954).
//!
//! Every finished step — command or delegation — leaves one `ToolResult`
//! carrying its `run_id` and `step_id`. The resume cursor skips a step whose
//! latest such row succeeded and hands that output to its dependents. A step
//! named in `--rerun`, or one whose latest row failed, runs again under a
//! fresh rerun generation, so its keys never collide with the attempt it
//! replaces (the dedup-aware writer would drop the new row) and the original
//! events stay as they were. A retry stays in its dispatch's generation.

use super::*;
use mur_common::channel::{ChannelActor, ChannelEvent, EventKind};

/// Identity of one result row: which run, which step, which rerun generation
/// (0 = the original dispatch), and for a delegation the member it went to
/// and the task id it ran under — together, the key to its full reply.
pub(super) struct ResultRow<'a> {
    pub(super) sid: &'a str,
    pub(super) run_id: &'a str,
    pub(super) rerun: u32,
    pub(super) delegation: Option<Delegated<'a>>,
}

/// Which member a delegation went to, and the task id it ran under.
pub(super) struct Delegated<'a> {
    pub(super) member: &'a str,
    pub(super) child_task_id: &'a str,
}

/// Append the step's `ToolResult` under `key`. The step already ran, so a
/// failed write cannot fail it — but it is said out loud: without this row
/// the resume cursor never sees the step done and a resumed run repeats it.
pub(super) fn append_result(
    mur_home: &Path,
    cid: &str,
    key: String,
    row: &ResultRow<'_>,
    result: &StepResult,
) {
    let (excerpt, truncated) = output_excerpt(&result.output_text);
    let mut payload = serde_json::json!({
        "step_id": row.sid,
        "exit_code": result.exit_code,
        "success": result.success,
        "output": excerpt,
        "truncated": truncated,
    });
    if !row.run_id.is_empty() {
        payload["run_id"] = row.run_id.into();
    }
    if row.rerun > 0 {
        payload["rerun"] = row.rerun.into();
    }
    if let Some(d) = &row.delegation {
        payload["member"] = d.member.into();
        payload["child_task_id"] = d.child_task_id.into();
    }
    let written = ChannelService::open(mur_home).and_then(|svc| {
        crate::channel_writer::append_as_writer(
            &svc,
            mur_home,
            cid,
            crate::channel_writer::Authorship::system(),
            EventKind::ToolResult,
            payload,
            Some(key),
        )
    });
    if let Err(e) = written {
        eprintln!(
            "  warning: step {}: its result was not recorded ({e:#}); a resumed run \
             will run it again",
            row.sid
        );
    }
}

/// This run's channel history, in `seq` order — the resume cursor's only
/// evidence of what already ran, and every "latest row" lookup below relies
/// on that order. Without a channel there is no history to read.
///
/// An unreadable log is an error, not an empty history: read as empty, it
/// would re-run (and re-bill) every step the run already finished. The step
/// fails instead, with the reason, and does not start.
pub(super) fn load_history(
    mur_home: &Path,
    cid: Option<&str>,
    sid: &str,
    step: &ProcedureStep,
) -> Result<Vec<ChannelEvent>, Box<StepResult>> {
    let Some(cid) = cid else {
        return Ok(Vec::new());
    };
    match ChannelService::open(mur_home).and_then(|svc| svc.load_events(cid)) {
        Ok(mut events) => {
            events.sort_by_key(|e| e.seq);
            Ok(events)
        }
        Err(e) => {
            let reason = format!(
                "cannot read this run's history on channel {cid} ({e:#}); step {sid} \
                 not started, as it may already have run"
            );
            eprintln!("  Step {sid}: {reason}");
            Err(Box::new(StepResult {
                exit_code: 1,
                output_text: reason,
                duration_ms: 0,
                failed_step: Some(step.description.clone()),
                success: false,
                blocked: false,
                stopped: false,
                cancel_refused: false,
                usage: TokenUsage::default(),
            }))
        }
    }
}

/// Upper bound on the retry attempts whose pre-`run_id` result keys are
/// probed. Keys are hashes, so each is one more probe per step; a manifest
/// asking for more retries than this predates no recorded run worth resuming.
const LEGACY_RETRY_KEYS_MAX: u32 = 64;

/// The keys a result row of `sid` was written under before rows carried a
/// `run_id`: `result` for the first attempt, `result#a{n}` for retry `n`
/// (`1..=max_retries`). A step that succeeded only on a retry is found by
/// the latter, or resuming such a run would repeat it.
pub(super) fn legacy_result_keys(
    cid: &str,
    run_id: &str,
    sid: &str,
    max_retries: u32,
) -> Vec<String> {
    std::iter::once("result".to_string())
        .chain((1..=max_retries.min(LEGACY_RETRY_KEYS_MAX)).map(|a| format!("result#a{a}")))
        .map(|suffix| idem_key(cid, run_id, sid, &suffix))
        .collect()
}

/// Whether `e` is a `ToolResult` of `sid` in this run. A run with no
/// `run_id` writes rows that carry none, so it matches exactly those: the
/// same scope its deterministic keys already had (they hash an empty id),
/// and without it a resume never found the `result#r{n}` row of a step it
/// had re-run, and ran that step again every time.
fn of_step(e: &ChannelEvent, run_id: &str, sid: &str) -> bool {
    let recorded = e.payload.get("run_id").and_then(|v| v.as_str());
    e.kind == EventKind::ToolResult
        && recorded == (!run_id.is_empty()).then_some(run_id)
        && e.payload.get("step_id").and_then(|v| v.as_str()) == Some(sid)
}

/// [`latest_result`] for `step`, probing the legacy key of every retry its
/// manifest allows. Without a channel nothing was recorded.
pub(super) fn step_latest_result<'e>(
    events: &'e [ChannelEvent],
    opts: &DagExecOptions<'_>,
    sid: &str,
    step: &ProcedureStep,
) -> Option<&'e ChannelEvent> {
    let (cid, run_id) = (opts.channel_id.as_deref()?, opts.run_id.as_str());
    let tries = step.retry.as_ref().map_or(1, |r| r.max_retries);
    latest_result(
        events,
        &legacy_result_keys(cid, run_id, sid, tries),
        run_id,
        sid,
    )
}

/// The latest `ToolResult` of `sid` in this run, successful or not, from
/// `events` in `seq` order ([`load_history`]). Rows written before results
/// carried a `run_id` are matched by their deterministic keys, `legacy_keys`
/// ([`legacy_result_keys`]).
///
/// A run with no `run_id` matches the rows that carry none ([`of_step`]).
///
/// Only the latest row counts: a rerun that failed must not leave an older
/// success standing in for the step, or its dependents resume on outputs
/// from different generations and the run reports success regardless.
pub(super) fn latest_result<'e>(
    events: &'e [ChannelEvent],
    legacy_keys: &[String],
    run_id: &str,
    sid: &str,
) -> Option<&'e ChannelEvent> {
    events.iter().rev().find(|e| {
        e.kind == EventKind::ToolResult
            && (e
                .idempotency_key
                .as_ref()
                .is_some_and(|k| legacy_keys.contains(k))
                || of_step(e, run_id, sid))
    })
}

/// Whether a recorded `ToolResult` is a success.
pub(super) fn succeeded(e: &ChannelEvent) -> bool {
    e.payload.get("success").and_then(|v| v.as_bool()) == Some(true)
}

/// The output a completed step hands on, and a warning when that output may
/// not be what dependents need. A delegation's full reply is a `Message` the
/// member it went to wrote under its task id; without one, the `ToolResult`
/// excerpt is all there is.
///
/// The reply is matched by actor id and task id, not by signature: the log
/// is read unverified here, as everywhere else in the executor. The task id
/// is a fresh UUID per dispatch, so only an agent that saw the delegation
/// could answer under it. Should a member write several messages under one
/// task id (progress, then the answer), the latest is taken as its reply.
pub(super) fn completed_output(
    events: &[ChannelEvent],
    done: &ChannelEvent,
    sid: &str,
) -> (String, Option<String>) {
    let field = |k: &str| done.payload.get(k).and_then(|v| v.as_str());
    if let (Some(member), Some(ct)) = (field("member"), field("child_task_id"))
        && let Some(text) = events.iter().rev().find_map(|e| {
            let reply = e.kind == EventKind::Message
                && matches!(&e.actor, ChannelActor::Agent { id } if id == member)
                && e.payload.get("task_id").and_then(|v| v.as_str()) == Some(ct);
            reply.then(|| e.payload.get("text").and_then(|v| v.as_str()))?
        })
    {
        return (text.to_string(), None);
    }
    let (text, _) = recorded_output(&done.payload);
    (text, recorded_output_warning(sid, &done.payload))
}

/// The latest rerun generation this run recorded for `sid`, if any row has
/// one; rows of the original dispatch carry none and count as generation 0.
pub(super) fn current_rerun(events: &[ChannelEvent], run_id: &str, sid: &str) -> u32 {
    events
        .iter()
        .filter(|e| of_step(e, run_id, sid))
        .filter_map(|e| e.payload.get("rerun").and_then(|v| v.as_u64()))
        .max()
        .map_or(0, |g| u32::try_from(g).unwrap_or(u32::MAX - 1))
}

/// The rerun generation this dispatch of `sid` runs under. A step named in
/// `--rerun`, or — on a plain resume — one whose latest result failed, runs
/// again under the next generation, so none of its keys collide with the
/// attempt it replaces. Anything else is 0.
///
/// Only a dispatch asks: its retries run under the generation it settled,
/// handed over in [`StepTry`]. Re-read from the log instead, a retry whose
/// failed attempt's row was never written would fall back a generation and
/// write under the keys of the run it replaces.
pub(super) fn rerun_generation(
    events: &[ChannelEvent],
    opts: &DagExecOptions<'_>,
    sid: &str,
    latest: Option<&ChannelEvent>,
) -> u32 {
    if opts.rerun.contains(sid) || (opts.rerun.is_empty() && latest.is_some_and(|e| !succeeded(e)))
    {
        next_rerun(events, &opts.run_id, sid)
    } else {
        0
    }
}

/// The rerun generation a recorded `ToolResult` belongs to (0 when it
/// carries none: the original dispatch).
pub(super) fn recorded_rerun(e: &ChannelEvent) -> u32 {
    e.payload
        .get("rerun")
        .and_then(|v| v.as_u64())
        .map_or(0, |g| u32::try_from(g).unwrap_or(u32::MAX))
}

/// The rerun generation a fresh dispatch of `sid` runs under: one past every
/// generation this run already recorded for it.
///
/// Only `ToolResult` rows count, so a rerun that died before writing one
/// leaves its generation to be reused. That is harmless: the only key a
/// generation shares across dispatches is `result`, which that rerun never
/// wrote; delegate and reply keys carry the fresh child task id.
pub(super) fn next_rerun(events: &[ChannelEvent], run_id: &str, sid: &str) -> u32 {
    current_rerun(events, run_id, sid).saturating_add(1)
}

/// The output a recorded `ToolResult` carries, and whether it is only an
/// excerpt. Rows written before the `truncated` flag existed are judged by
/// shape: a full-length excerpt ending in the truncation mark.
pub(super) fn recorded_output(payload: &serde_json::Value) -> (String, bool) {
    let text = payload
        .get("output")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let truncated = match payload.get("truncated").and_then(|v| v.as_bool()) {
        Some(flag) => flag,
        None => text.ends_with('…') && text.chars().count() > CHANNEL_EXCERPT_MAX_CHARS,
    };
    (text, truncated)
}

/// The excerpt of `text` a `ToolResult` records, and whether it is cut short.
pub(super) fn output_excerpt(text: &str) -> (String, bool) {
    (
        truncate_chars(text, CHANNEL_EXCERPT_MAX_CHARS),
        text.chars().nth(CHANNEL_EXCERPT_MAX_CHARS).is_some(),
    )
}

/// Why a recorded output handed to dependents may not be what they need. A
/// row with no `output` string would otherwise pass an empty string on
/// silently — the very bug #2954 fixed, minus the symptom.
pub(super) fn recorded_output_warning(sid: &str, payload: &serde_json::Value) -> Option<String> {
    if !payload.get("output").is_some_and(|v| v.is_string()) {
        return Some(format!(
            "step {sid}: its recorded result carries no output text; dependents get none"
        ));
    }
    recorded_output(payload).1.then(|| {
        format!(
            "step {sid}: only a {CHANNEL_EXCERPT_MAX_CHARS}-char excerpt of its output was \
             recorded; dependents get the excerpt, not the full output"
        )
    })
}

/// A skipped step's output, and a warning when it may not be what its
/// dependents need.
pub(super) type KeptOutput = (String, Option<String>);

/// What a step that already finished hands on instead of running: its
/// recorded output (and a warning about it) — from its latest successful
/// `ToolResult`, or for a delegation recorded before those existed, from the
/// member's reply. A step `--rerun` did not name, with no such record, gets
/// the refusal that fails it unrun. `None` lets the step run: a plain resume
/// of an unfinished step, or a step the rerun names.
///
/// A rerun dispatches exactly the steps it names (#2954). Every other step
/// either proves it finished or stops the rerun: dispatching it would repeat
/// side effects the operator did not ask to repeat.
pub(super) fn kept_output(
    events: &[ChannelEvent],
    opts: &DagExecOptions<'_>,
    sid: &str,
    step: &ProcedureStep,
    latest: Option<&ChannelEvent>,
) -> Option<Result<KeptOutput, Box<StepResult>>> {
    if let Some(done) = latest.filter(|e| succeeded(e)) {
        return Some(Ok(completed_output(events, done, sid)));
    }
    if latest.is_none()
        && let Some(reply) = legacy_delegation_reply(events, opts, sid, step)
    {
        return Some(Ok((reply, None)));
    }
    if !excluded_by_rerun(opts, sid) {
        return None;
    }
    Some(Err(rerun_refusal(opts, sid, step)))
}

/// Which try of a step this is: `retry` 0 is its dispatch, `n` its `n`th
/// retry. `rerun` is the generation the dispatch settled — `None` until it
/// has — and every retry runs under that same one.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct StepTry {
    pub(super) retry: u32,
    pub(super) rerun: Option<u32>,
}

/// Whether `--rerun` leaves `sid` out: this is a rerun, and `sid` is not
/// one of the steps it names. Such a step may only hand on what it recorded.
pub(super) fn excluded_by_rerun(opts: &DagExecOptions<'_>, sid: &str) -> bool {
    !opts.rerun.is_empty() && !opts.rerun.contains(sid)
}

/// The failure of a step [`excluded_by_rerun`] that has nothing recorded
/// to hand on — or that failed anyway and came up for a retry. Either way it
/// is not dispatched: a rerun runs exactly the steps it names (#2954).
pub(super) fn rerun_refusal(
    opts: &DagExecOptions<'_>,
    sid: &str,
    step: &ProcedureStep,
) -> Box<StepResult> {
    let reason = format!(
        "step {sid} has no successful recorded result in run {}; --rerun runs only \
         the steps it names, so it was not dispatched — name it in --rerun to run it again",
        opts.run_id
    );
    eprintln!("  Step {sid}: {reason}");
    Box::new(StepResult {
        exit_code: 1,
        output_text: reason,
        duration_ms: 0,
        failed_step: Some(step.description.clone()),
        success: false,
        blocked: false,
        stopped: false,
        cancel_refused: false,
        usage: TokenUsage::default(),
    })
}

/// The reply of a delegation recorded before delegations wrote a
/// `ToolResult`: the latest `Delegation` this run made for `sid` — matched by
/// its deterministic key, `delegate[#a{n}]#{child_task_id}` — answered by a
/// `Message` from the member it went to under that task id. A delegation
/// with no reply did not finish and yields `None`. Without this, resuming
/// such a run dispatched every delegation it had already finished again.
pub(super) fn legacy_delegation_reply(
    events: &[ChannelEvent],
    opts: &DagExecOptions<'_>,
    sid: &str,
    step: &ProcedureStep,
) -> Option<String> {
    let (cid, run_id) = (opts.channel_id.as_deref()?, opts.run_id.as_str());
    step.delegate_to.as_ref()?;
    let tries = step.retry.as_ref().map_or(1, |r| r.max_retries);
    let bases: Vec<String> = std::iter::once("delegate".to_string())
        .chain((1..=tries.min(LEGACY_RETRY_KEYS_MAX)).map(|a| format!("delegate#a{a}")))
        .collect();
    let field = |e: &'_ ChannelEvent, k: &str| -> Option<String> {
        e.payload
            .get(k)
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    let deleg = events.iter().rev().find(|e| {
        e.kind == EventKind::Delegation
            && field(e, "child_task_id").is_some_and(|ct| {
                bases.iter().any(|b| {
                    e.idempotency_key.as_deref()
                        == Some(idem_key(cid, run_id, sid, &format!("{b}#{ct}")).as_str())
                })
            })
    })?;
    let (member, ct) = (
        field(deleg, "target_agent")?,
        field(deleg, "child_task_id")?,
    );
    events.iter().rev().find_map(|e| {
        let reply = e.kind == EventKind::Message
            && matches!(&e.actor, ChannelActor::Agent { id } if *id == member)
            && field(e, "task_id").as_deref() == Some(ct.as_str());
        reply
            .then(|| field(e, "text"))
            .flatten()
            .filter(|t| !t.trim().is_empty())
    })
}

/// The result of a step skipped because it already finished.
pub(super) fn skipped_result(output_text: String) -> StepResult {
    StepResult {
        exit_code: 0,
        output_text,
        duration_ms: 0,
        failed_step: None,
        success: true,
        blocked: false,
        stopped: false,
        cancel_refused: false,
        usage: TokenUsage::default(),
    }
}

/// Record which attempt later step events report. Poisoning cannot lose it:
/// the value is `Copy` and written whole.
pub(super) fn set_attempt(
    current: &std::sync::Mutex<crate::run_status::StepAttempt>,
    a: crate::run_status::StepAttempt,
) {
    *current.lock().unwrap_or_else(|e| e.into_inner()) = a;
}

/// The attempt step events currently report.
pub(super) fn get_attempt(
    current: &std::sync::Mutex<crate::run_status::StepAttempt>,
) -> crate::run_status::StepAttempt {
    *current.lock().unwrap_or_else(|e| e.into_inner())
}
