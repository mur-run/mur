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
/// `Running` on disk, and the request is what a restart acts on.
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

/// Recovery for a cancel whose outcome never reached disk (a failed save, or
/// a crash between the halt and the save): before a claim, every job that
/// still reads `Running` and has a cancel request is finished `Canceled`.
/// Runs under the fleet's run lock, so no live iteration owns such a job; a
/// paused run's job is left alone (its cancel is the resume's to act on).
///
/// Returns the ids whose requests must survive the claim-time sweep: the
/// ones whose save failed again, so the next claim retries them.
pub(super) fn settle_unrecorded(mur_home: &Path, name: &str) -> Vec<String> {
    let requested = match control::cancel_requests(mur_home, name) {
        Ok(ids) if !ids.is_empty() => ids,
        Ok(_) => return Vec::new(),
        Err(error) => {
            tracing::warn!(fleet = %name, %error, "fleet loop: cancel requests unreadable");
            return Vec::new();
        }
    };
    let paused = crate::cmd::fleet::jobs::paused_job_id(mur_home, name);
    let Ok(jobs) = crate::cmd::fleet::jobs::list_jobs_raw(mur_home, name) else {
        // Unreadable jobs: keep every request rather than sweep one blind.
        return requested;
    };
    let mut keep = Vec::new();
    for mut job in jobs {
        if job.status != JobStatus::Running
            || !requested.contains(&job.id)
            || paused.as_deref() == Some(job.id.as_str())
        {
            continue;
        }
        job.status = JobStatus::Canceled;
        job.error = Some(CANCEL_JOB_ERROR.to_string());
        job.finished_at = Some(chrono::Utc::now().to_rfc3339());
        if let Err(error) = crate::cmd::fleet::jobs::save_job(mur_home, name, &job) {
            tracing::warn!(fleet = %name, job = %job.id, %error, "fleet loop: unrecorded cancel still not saved; request kept");
            keep.push(job.id);
        }
    }
    keep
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
