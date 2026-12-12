//! The cancel path of the fleet loop (running-job cancel design §4).
//!
//! `mur fleet cancel` writes a per-job `.canceled/<job_id>` sentinel. The halt
//! signal the loop hands the DAG fires `HaltReason::Cancel` for that job and
//! sets a latch; this module is what the loop does with the answer.

use super::guarded_steps::{JobExit, settle_iteration_exit};
use super::job_events::{CancelReason, FleetJobPayload};
use super::*;
use crate::cmd::fleet::control::{self, CancelLatch};

/// The job's `error` text. Not the kill-switch's wording.
pub(super) const CANCEL_JOB_ERROR: &str = "canceled by `mur fleet cancel`";

/// Did this iteration end because the operator cancelled its job?
///
/// Also the one place a satisfied sentinel is removed: once the latch is set
/// the file has done its work whatever the outcome (Done, Failed or Stopped),
/// and the latch, not the file, is what the loop reads from here on.
/// `.stopped` still wins: if it is set too, the stopped branch ends the run.
pub(super) fn cancelled_iteration(
    latch: &CancelLatch,
    out: &mur_common::pipeline::PipelineOutput,
    mur_home: &Path,
    name: &str,
    job: Option<&Job>,
) -> bool {
    if !latch.is_set() {
        return false;
    }
    if let Some(job) = job
        && let Err(error) = control::clear_cancel(mur_home, name, &job.id)
    {
        // The latch already holds the answer; a leftover file only names this
        // finished job and the next claim sweeps it.
        tracing::warn!(fleet = %name, job = %job.id, %error, "fleet loop: cancel sentinel not removed");
    }
    out.status == mur_common::pipeline::PipelineStatus::Stopped
        && !control::is_stopped(mur_home, name)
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
    /// Already includes what this iteration burned.
    pub spent: f64,
}

/// Close a cancelled iteration: the job is `Canceled`, the spend is recorded,
/// the channel gets its `job_canceled` note. `settle_iteration_exit` also
/// prints `iteration_summary_line` (a `Finished` exit, design §4 step 3), so
/// no second print belongs here. The caller then `continue`s,
/// before synthesis (a paid call) and before the tail of the loop.
pub(super) fn record_cancel(
    c: &CancelledIteration<'_>,
    job: Option<&mut Job>,
    progress: &Mutex<RunProgress>,
) {
    let job_id = job.as_ref().map(|j| j.id.clone());
    settle_iteration_exit(
        c.mur_home,
        &c.fleet.name,
        c.iteration_run_id,
        job,
        JobExit::Finished(JobStatus::Canceled, CANCEL_JOB_ERROR.to_string()),
        c.spent,
        progress,
    );
    let Some(job_id) = job_id else { return };
    let payload = FleetJobPayload::JobCanceled {
        job_id,
        run_id: c.run_id.to_string(),
        iteration_run_id: c.iteration_run_id.to_string(),
        iteration: c.iteration,
        spent_usd: c.spent,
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
