//! The cancel path of the fleet loop (running-job cancel design §4).
//!
//! `mur fleet cancel` writes a per-job `.canceled/<job_id>` sentinel. The halt
//! signal the loop hands the DAG fires `HaltReason::Cancel` for that job and
//! sets a latch; this module is what the loop does with the answer. The
//! router's planning turn polls the same sentinel once the job is claimed
//! ([`planning_cancelled`]), so a cancel is not held back until the DAG starts.
//!
//! Scope boundary: the router's synthesis turn is NOT cancelable. The latch
//! is read once, when the DAG returns; a request that lands after that point
//! does not interrupt synthesis and does not itself cancel the job; the job
//! follows the normal completion path (`Done`, or `Blocked` when the round
//! is awaiting approval). The CLI surface (PR4/4) must not offer cancel for
//! a job in this phase.

use super::guarded_steps::{JobExit, settle_iteration_exit};
use super::job_events::{CancelReason, FleetJobPayload};
use super::*;
use crate::cmd::fleet::control::{self, CancelLatch};
use crate::cmd::fleet::plan::PlanHalt;
use mur_common::skill::manifest::Procedure;
use std::ops::ControlFlow;

/// The job's `error` text. Not the kill-switch's wording; the one-shot run
/// uses the same constant.
pub(super) use crate::cmd::fleet::cancel::CANCEL_JOB_ERROR;

/// Did this iteration end because the operator cancelled its job?
///
/// The latch answers, not the sentinel file: it is set only when Cancel is
/// the reason the executor halted on, so a cap or a pause that decided the
/// halt first is never relabelled a cancel. `.stopped` still wins: if it is
/// set too, the stopped branch ends the run.
///
/// The sentinel is NOT removed here: it goes only once the job's outcome is
/// on disk ([`clear_satisfied`]), so a crash in between leaves the request
/// for a restart to honour instead of a `Running` job nobody can cancel.
pub(super) fn cancelled_iteration(
    latch: &CancelLatch,
    out: &mur_common::pipeline::PipelineOutput,
    mur_home: &Path,
    name: &str,
) -> bool {
    latch.is_set()
        && out.status == mur_common::pipeline::PipelineStatus::Stopped
        && !control::is_stopped(mur_home, name)
}

/// Remove a satisfied cancel sentinel, once the job file that records the
/// outcome (Canceled, Failed on a refused cancel, or Canceled by a stop) has
/// been saved. `saved == false` keeps the request: the job still reads
/// `Running` on disk, and its recorded outcome (`cancel_recovery`) is what
/// the next claim replays.
pub(super) fn clear_satisfied(
    latch: &CancelLatch,
    mur_home: &Path,
    name: &str,
    job: Option<&Job>,
    saved: bool,
) {
    let Some(job) = job.filter(|_| latch.is_set()) else {
        return;
    };
    if !saved {
        tracing::warn!(fleet = %name, job = %job.id, "fleet loop: job outcome not saved; cancel request kept");
        return;
    }
    if let Err(error) = control::clear_cancel(mur_home, name, &job.id) {
        // The outcome is on disk; a leftover file only names this finished
        // job and the next claim sweeps it.
        tracing::warn!(fleet = %name, job = %job.id, %error, "fleet loop: cancel sentinel not removed");
    }
}

/// What the loop knows about the iteration it is closing.
pub(super) struct CancelledIteration<'a> {
    pub mur_home: &'a Path,
    pub fleet: &'a Fleet,
    pub svc: &'a mur_channel::ChannelService,
    /// The outer run id.
    pub run_id: &'a str,
    /// The per-iteration id the job was run under.
    pub iteration_run_id: &'a str,
    /// Already incremented: this iteration counts (design finding 6).
    pub iteration: u32,
    /// The run's total, already including what this iteration burned.
    pub spent: f64,
    /// What this iteration alone burned: the `job_canceled` note's figure.
    pub iteration_cost: f64,
}

/// Close a cancelled iteration: the job is `Canceled`, the spend is recorded,
/// the channel gets its `job_canceled` note. `settle_iteration_exit` also
/// prints `iteration_summary_line` (a `Finished` exit, design §4 step 3), so
/// no second print belongs here. The caller then `continue`s,
/// before synthesis (a paid call) and before the tail of the loop. The
/// sentinel is removed only after the job file is saved ([`clear_satisfied`]).
///
/// Returns whether the outcome reached disk. `false` means the job still
/// reads `Running` and its request is kept; the caller must end the run
/// rather than claim another job, and no `job_canceled` note is written for
/// an outcome that was not recorded.
pub(super) fn record_cancel(
    c: &CancelledIteration<'_>,
    latch: &CancelLatch,
    mut job: Option<&mut Job>,
    progress: &Mutex<RunProgress>,
) -> bool {
    let job_id = job.as_ref().map(|j| j.id.clone());
    let saved = settle_iteration_exit(
        c.mur_home,
        &c.fleet.name,
        c.iteration_run_id,
        job.as_deref_mut(),
        JobExit::Finished(JobStatus::Canceled, CANCEL_JOB_ERROR.to_string()),
        c.spent,
        progress,
    );
    clear_satisfied(latch, c.mur_home, &c.fleet.name, job.as_deref(), saved);
    if !saved {
        return false;
    }
    let Some(job_id) = job_id else { return true };
    let payload = FleetJobPayload::JobCanceled {
        job_id,
        run_id: c.run_id.to_string(),
        iteration_run_id: c.iteration_run_id.to_string(),
        iteration: c.iteration,
        spent_usd: c.iteration_cost,
        reason: CancelReason::Operator,
    };
    // Best-effort: the job file is the record that matters.
    if let Err(error) = crate::channel_writer::append_as_writer(
        c.svc,
        c.mur_home,
        &c.fleet.channel_id,
        crate::channel_writer::Authorship::system(),
        mur_common::channel::EventKind::Note,
        payload.to_note_payload(),
        Some(payload.idempotency_key()),
    ) {
        tracing::warn!(fleet = %c.fleet.name, %error, "could not write job_canceled to the channel");
    }
    true
}

/// The job's `error` when the router refused the `tasks/cancel` a job cancel
/// sent during planning: not a clean cancel, the turn may still be billing.
pub(super) const PLANNING_CANCEL_REFUSED: &str = "canceled by `mur fleet cancel` while the router \
     was planning, but the router refused the cancel; its planning turn may still be running";

/// How a planning turn that a job cancel ended leaves the iteration.
pub(super) enum PlanningCancel {
    /// The router accepted: close the iteration as cancelled and go on.
    Cancelled,
    /// The router refused: the job fails and the run ends, as a member's
    /// refused cancel does.
    Refused(LoopStop),
}

/// Did `mur fleet cancel` end this iteration's planning turn? `None` when it
/// did not (no cancel, or `.stopped` is set too and wins): the caller settles
/// the halt as a stop. Like [`cancelled_iteration`], the sentinel is NOT
/// removed here; it goes once the job's outcome is saved ([`clear_satisfied`]).
/// A refused cancel is settled on the job (the caller saves it).
pub(super) fn planning_cancelled(
    latch: &CancelLatch,
    halt: &PlanHalt,
    mur_home: &Path,
    name: &str,
    job: Option<&mut Job>,
    run_id: &str,
) -> Option<PlanningCancel> {
    if !latch.is_set() || control::is_stopped(mur_home, name) {
        return None;
    }
    match halt {
        PlanHalt::Stopped => Some(PlanningCancel::Cancelled),
        PlanHalt::CancelRefused(e) => {
            if let Some(job) = job {
                job.run_id = Some(run_id.to_string());
                job.finished_at = Some(chrono::Utc::now().to_rfc3339());
                job.status = JobStatus::Failed;
                job.error = Some(format!("{PLANNING_CANCEL_REFUSED}: {e:#}"));
            }
            Some(PlanningCancel::Refused(LoopStop::IterationFailed))
        }
    }
}

/// The router's planning turn for this iteration. The job is `Running` from
/// its claim, so the turn polls a cancel naming `job_id` as well as the
/// kill-switch (Stop still outranks it); the latch says a cancel ended it.
pub(super) fn plan_for_job(
    mur_home: &Path,
    planning_fleet: &Fleet,
    goal: &str,
    events: &[mur_common::channel::ChannelEvent],
    meter: &crate::cmd::fleet::oneshot_budget::OneShotBudget,
    job_id: Option<&str>,
) -> (Result<Option<Procedure>, PlanHalt>, CancelLatch) {
    let (stop, latch) = control::planning_signal(mur_home, &planning_fleet.name, job_id);
    let planned = crate::cmd::fleet::plan::plan_via_router(
        mur_home,
        planning_fleet,
        goal,
        events,
        Some(&stop),
        meter,
    );
    (planned, latch)
}

/// What the loop hands the code that closes a cancelled iteration.
pub(super) struct LoopScope<'a> {
    pub mur_home: &'a Path,
    pub fleet: &'a Fleet,
    pub svc: &'a mur_channel::ChannelService,
    /// The outer run id.
    pub run_id: &'a str,
    pub meter: &'a crate::cmd::fleet::oneshot_budget::OneShotBudget,
    pub progress: &'a Mutex<RunProgress>,
}

/// The loop counters a cancelled planning turn moves.
pub(super) struct LoopTally<'a> {
    pub iteration: &'a mut u32,
    pub spent: &'a mut f64,
    pub metered: &'a mut f64,
    pub last_seq: &'a mut u64,
    pub last_progress: &'a mut clock::Stopwatch,
}

impl<'a> LoopTally<'a> {
    /// The loop's `(iteration, spent, metered)` and stuck-clock
    /// `(last_seq, last_progress)` counters, borrowed for one close.
    pub fn of(
        (iteration, spent, metered): (&'a mut u32, &'a mut f64, &'a mut f64),
        (last_seq, last_progress): (&'a mut u64, &'a mut clock::Stopwatch),
    ) -> Self {
        Self {
            iteration,
            spent,
            metered,
            last_seq,
            last_progress,
        }
    }
}

/// Close an iteration `mur fleet cancel` ended (in the DAG or while the
/// router planned): it counts, the meter's spend since the last iteration is
/// billed, the job is `Canceled` with the `job_canceled` note, and the stuck
/// clock moves. A planning turn the cancel cut short reports no usage, so its
/// own tokens are not in that spend (the same gap a stop has, #2502). Returns
/// [`record_cancel`]'s answer: `false` means the outcome is not on disk and
/// the caller must end the run instead of claiming another job.
pub(super) fn close_cancelled(
    s: &LoopScope<'_>,
    latch: &CancelLatch,
    iteration_run_id: &str,
    job: Option<&mut Job>,
    t: LoopTally<'_>,
) -> Result<bool> {
    *t.iteration += 1;
    let cost = super::meter::iteration_cost(s.meter, t.metered);
    *t.spent += cost;
    let c = CancelledIteration {
        mur_home: s.mur_home,
        fleet: s.fleet,
        svc: s.svc,
        run_id: s.run_id,
        iteration_run_id,
        iteration: *t.iteration,
        spent: *t.spent,
        iteration_cost: cost,
    };
    if !record_cancel(&c, latch, job, s.progress) {
        return Ok(false);
    }
    advance_stuck_clock(s.svc, &s.fleet.channel_id, t.last_seq, t.last_progress)?;
    Ok(true)
}

/// The router's planning turn was halted (#2502 for a stop, this PR for a
/// cancel). A clean cancel of the claimed job closes the iteration like a
/// cancelled DAG does (counted, metered spend billed, `job_canceled` noted,
/// stuck clock moved) and the loop goes on: `Continue`. A refused cancel
/// counts and bills the iteration too, as a DAG's refused cancel does, then
/// ends the run; a stop ends it as before (#2502). `Break`, with the job saved.
/// After a cancel (clean or refused) the progress file stops showing the
/// previous iteration's plan; a stop leaves it as before (#2502).
pub(super) fn settle_planning_halt(
    s: &LoopScope<'_>,
    halt: PlanHalt,
    latch: &CancelLatch,
    mut job: Option<&mut Job>,
    t: LoopTally<'_>,
) -> Result<ControlFlow<LoopStop>> {
    let name = s.fleet.name.as_str();
    let iteration_run_id = format!("{}-{}", s.run_id, *t.iteration);
    let verdict = planning_cancelled(
        latch,
        &halt,
        s.mur_home,
        name,
        job.as_deref_mut(),
        &iteration_run_id,
    );
    let stop = match verdict {
        Some(PlanningCancel::Cancelled) => {
            planning_progress(s.progress, *t.iteration + 1);
            // Not on disk: end the run, the next claim recovers the request.
            return Ok(if close_cancelled(s, latch, &iteration_run_id, job, t)? {
                ControlFlow::Continue(())
            } else {
                ControlFlow::Break(LoopStop::IterationFailed)
            });
        }
        Some(PlanningCancel::Refused(stop)) => {
            *t.iteration += 1;
            *t.spent += super::meter::iteration_cost(s.meter, t.metered);
            planning_progress(s.progress, *t.iteration);
            let mut g = lock_progress(s.progress);
            g.spend_usd = *t.spent;
            g.save(s.mur_home, name);
            drop(g);
            stop
        }
        None => crate::cmd::fleet::plan_halt::settle(halt, job.as_deref_mut(), s.run_id),
    };
    let saved = job
        .as_deref()
        .is_none_or(|j| super::cancel_recovery::save_outcome(s.mur_home, name, j));
    clear_satisfied(latch, s.mur_home, name, job.as_deref(), saved);
    Ok(ControlFlow::Break(stop))
}

/// The iteration a planning halt closed has no plan: show its number and no
/// steps, never the previous iteration's (saved by whoever settles the job).
fn planning_progress(progress: &Mutex<RunProgress>, iteration: u32) {
    let mut g = lock_progress(progress);
    g.iteration = iteration;
    g.steps.clear();
}

/// Stuck-detection bookkeeping shared by the normal tail and a cancelled
/// iteration (design §4 step 4): an agent-authored event since `last_seq` is
/// progress and resets the clock, and `last_seq` moves to the channel tail
/// either way. Returns the events so the caller can reuse them.
pub(super) fn advance_stuck_clock(
    svc: &mur_channel::ChannelService,
    channel_id: &str,
    last_seq: &mut u64,
    last_progress: &mut clock::Stopwatch,
) -> Result<Vec<ChannelEvent>> {
    let events = svc.load_events(channel_id)?;
    let progressed = member_progressed(&events, *last_seq);
    *last_seq = events.last().map(|e| e.seq).unwrap_or(*last_seq);
    if progressed {
        *last_progress = clock::Stopwatch::fresh();
    }
    Ok(events)
}
