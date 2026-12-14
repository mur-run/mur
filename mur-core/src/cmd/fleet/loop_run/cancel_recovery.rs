//! Recovery for a job a cancel touched whose outcome never reached the job
//! file (PR #2823 review, round 3).
//!
//! A cancel request proves only that someone asked. The outcome is what the
//! loop decided after the executor returned: `Canceled` for an honoured
//! cancel, `Failed` for a refused one, the stop's wording when a stop
//! outranked it. So that outcome is written down FIRST, as a pending record
//! under the fleet's state dir, and only then is the job file saved. Recovery
//! replays the record; it never infers an outcome from the request.
//!
//! A `Running` job with a request and no record ended before the loop decided
//! anything (a crash mid-iteration, or a record that could not be written
//! either). Its outcome is unknown, so it is ended `Failed` with
//! [`UNRECORDED_ERROR`], never reported as a clean cancel.
//!
//! The claim-time sweep works from a snapshot: it lists the requests first,
//! then the jobs, and removes only listed requests whose job is terminal or
//! absent. A request written after the listing is never touched, and a
//! request for a job still `Running` (a paused one, or one whose outcome
//! could not be saved again) always survives. Terminal is final, so a request
//! re-persisted under a listed name is removed only when it is moot.
//!
//! Everything here runs under the fleet's run lock (`run_lock::acquire`, also
//! taken by the one-shot run), so no live iteration owns a job it touches.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use mur_common::fleet::{Job, JobStatus};

use crate::cmd::fleet::{control, jobs, store};

/// Directory of pending outcome records, under the fleet's state dir.
pub(super) const PENDING_DIR: &str = "cancel-outcomes";

/// A recovered job whose outcome was never decided. Not the cancel wording:
/// nobody knows the member stopped.
pub(super) const UNRECORDED_ERROR: &str =
    "cancel requested, but the run ended before the job's outcome was recorded";

fn pending_dir(mur_home: &Path, name: &str) -> PathBuf {
    store::state_dir(mur_home, name).join(PENDING_DIR)
}

fn pending_path(mur_home: &Path, name: &str, job_id: &str) -> PathBuf {
    pending_dir(mur_home, name).join(format!("{job_id}.yaml"))
}

/// Save a finished job's outcome. When a cancel request names the job, the
/// outcome is recorded as pending first and dropped once the job file holds
/// it, so a failed save (or a crash) leaves recovery the real outcome to
/// replay. Returns whether the job file was saved.
pub(super) fn save_outcome(mur_home: &Path, name: &str, job: &Job) -> bool {
    let guarded = control::is_cancel_for(mur_home, name, &job.id);
    if guarded && let Err(error) = write_pending(mur_home, name, job) {
        // Recovery falls back to the conservative `Failed`.
        tracing::warn!(fleet = %name, job = %job.id, %error, "fleet loop: pending outcome not recorded");
    }
    if let Err(error) = jobs::save_job(mur_home, name, job) {
        tracing::warn!(fleet = %name, job = %job.id, %error, "fleet loop: job outcome not saved");
        return false;
    }
    if guarded {
        forget_pending(mur_home, name, &job.id);
    }
    true
}

fn write_pending(mur_home: &Path, name: &str, job: &Job) -> Result<()> {
    use std::io::Write;
    anyhow::ensure!(
        mur_common::paths::is_single_segment(&job.id),
        "job id '{}' is not a single path segment",
        job.id
    );
    let dir = pending_dir(mur_home, name);
    std::fs::create_dir_all(&dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    tmp.write_all(serde_yaml::to_string(job)?.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(pending_path(mur_home, name, &job.id))
        .map_err(|e| e.error)?;
    Ok(())
}

fn forget_pending(mur_home: &Path, name: &str, job_id: &str) {
    match std::fs::remove_file(pending_path(mur_home, name, job_id)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        // Harmless: recovery drops a record whose job is no longer `Running`.
        Err(error) => {
            tracing::warn!(fleet = %name, job = %job_id, %error, "fleet loop: pending outcome not removed")
        }
    }
}

/// The pending records on disk. A record that does not parse, or whose id
/// does not match its file name, is skipped (and left for an operator).
fn pending_outcomes(mur_home: &Path, name: &str) -> Result<Vec<Job>> {
    let entries = match std::fs::read_dir(pending_dir(mur_home, name)) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let Some(stem) = path
            .file_name()
            .and_then(|f| f.to_str())
            .and_then(|f| f.strip_suffix(".yaml"))
            .map(str::to_string)
        else {
            continue;
        };
        if !mur_common::paths::is_single_segment(&stem) || !path.is_file() {
            continue;
        }
        match std::fs::read_to_string(&path)
            .map_err(anyhow::Error::from)
            .and_then(|y| serde_yaml::from_str::<Job>(&y).map_err(Into::into))
        {
            Ok(job) if job.id == stem => out.push(job),
            Ok(_) => {
                tracing::warn!(fleet = %name, file = %path.display(), "fleet loop: pending outcome names another job; skipped")
            }
            Err(error) => {
                tracing::warn!(fleet = %name, file = %path.display(), %error, "fleet loop: pending outcome unreadable; skipped")
            }
        }
    }
    Ok(out)
}

/// Before a claim: finish every job a cancel touched whose outcome never
/// reached its job file. A recorded outcome is replayed as recorded; a
/// `Running` job with a request and no record is ended `Failed`
/// ([`UNRECORDED_ERROR`]). A paused run's job is left alone: its cancel is
/// the resume's to act on. A save that fails again keeps the record and the
/// request, so the next claim retries.
///
/// Fail-closed: an error here (a listing that cannot be read, or an outcome
/// that still cannot be saved) is returned, and the caller must not claim
/// another job. Claiming past a job that still reads `Running`, whose member
/// may have refused the cancel and still be working, would run two jobs at
/// once with one of them unrecorded (PR #2823 review, full pass, P1-1).
pub(super) fn recover(mur_home: &Path, name: &str) -> Result<()> {
    // The paused run's job, if any. A pause whose checkpoint cannot be read
    // could name any `Running` job: leave it all for the resume or the stop.
    let paused = match control::paused_run_id(mur_home, name) {
        None => None,
        Some(run_id) => match super::checkpoint::load(mur_home, name, &run_id) {
            Ok(Some(cp)) => cp.job_id,
            _ => return Ok(()),
        },
    };
    let pending = pending_outcomes(mur_home, name)?;
    let requested = control::cancel_requests(mur_home, name)?;
    if pending.is_empty() && requested.is_empty() {
        return Ok(());
    }
    let jobs = jobs::list_jobs_raw(mur_home, name)?;
    let is_open = |id: &str| {
        paused.as_deref() != Some(id)
            && jobs
                .iter()
                .any(|j| j.id == id && j.status == JobStatus::Running)
    };
    for outcome in &pending {
        if !is_open(&outcome.id) {
            // Already saved (a crash after the save), gone, or paused.
            if paused.as_deref() != Some(outcome.id.as_str()) {
                forget_pending(mur_home, name, &outcome.id);
            }
            continue;
        }
        settle(mur_home, name, outcome)?;
    }
    for job in &jobs {
        if !requested.contains(&job.id)
            || !is_open(&job.id)
            || pending.iter().any(|p| p.id == job.id)
        {
            continue;
        }
        let mut job = job.clone();
        job.status = JobStatus::Failed;
        job.error = Some(UNRECORDED_ERROR.to_string());
        job.finished_at = Some(chrono::Utc::now().to_rfc3339());
        settle(mur_home, name, &job)?;
    }
    Ok(())
}

/// Save a recovered outcome; once it is on disk, drop its record and request.
/// A save that fails keeps both and is returned: the job still reads
/// `Running`, so nothing may be claimed after it.
fn settle(mur_home: &Path, name: &str, job: &Job) -> Result<()> {
    jobs::save_job(mur_home, name, job).with_context(|| {
        format!(
            "job {} has a cancel outcome that cannot be saved; no further job is claimed until it is",
            job.id
        )
    })?;
    forget_pending(mur_home, name, &job.id);
    if let Err(error) = control::clear_cancel(mur_home, name, &job.id) {
        // The job is terminal now; the next sweep takes the request.
        tracing::warn!(fleet = %name, job = %job.id, %error, "fleet loop: cancel request not removed");
    }
    Ok(())
}

/// Remove the cancel requests that are moot: listed first, then judged
/// against a jobs listing taken after, and removed only when the job is
/// terminal or does not exist. A request for a job that is queued, running,
/// paused or blocked is never removed here.
pub(super) fn sweep_settled(mur_home: &Path, name: &str) {
    sweep_settled_with(mur_home, name, || {});
}

/// [`sweep_settled`] with a seam that runs after the jobs listing and before
/// any removal: the window in which a job enqueued and canceled is missing
/// from the snapshot, so its request must be protected by not being listed.
fn sweep_settled_with(mur_home: &Path, name: &str, after_jobs_listed: impl FnOnce()) {
    let swept = control::cancel_requests(mur_home, name).and_then(|listed| {
        if listed.is_empty() {
            return Ok(0);
        }
        let jobs = jobs::list_jobs_raw(mur_home, name)?;
        after_jobs_listed();
        control::clear_listed_cancels(mur_home, name, &listed, |id| {
            jobs.iter()
                .find(|j| j.id == id)
                .is_none_or(|j| j.status.is_terminal())
        })
    });
    if let Err(error) = swept {
        // Not fatal: a leftover request names a job that cannot run again.
        tracing::warn!(fleet = %name, %error, "fleet loop: stale cancel sweep failed");
    }
}

#[cfg(all(test, unix))]
#[path = "cancel_recovery_tests.rs"]
mod tests;
