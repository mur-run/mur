//! The queued → running and queued → canceled transitions of a fleet job
//! (#2883). A run claiming a job and `mur fleet cancel` dequeuing it are both
//! read-modify-write cycles on the same job file; each saves a whole `Job`,
//! so without a shared lock whichever saves last wins: a claimed job can read
//! `canceled` while it runs, or a job reported dequeued can run anyway.
//!
//! Both transitions take [`queue_lock`] around the read, the check and the
//! save, and nothing else: never across the y/N prompt, the cancel wait or
//! the run itself. A run's later writes (its terminal status) need no lock:
//! once a job is `running` the cancel no longer writes it, it only asks.

use std::path::Path;

use anyhow::{Context, Result, bail};
use mur_common::fleet::{Job, JobStatus, valid_fleet_name};

use super::jobs::{list_jobs_raw, save_job};
use super::store;

/// Lock file serializing claim and dequeue, in the fleet's state dir. It is
/// never deleted: removing it would let a waiter lock an unlinked inode while
/// a newcomer locks a fresh one, which is the race again.
pub(crate) const QUEUE_LOCK_FILE: &str = ".queue.lock";

/// Exclusive cross-process lock over the fleet's queue transitions, released
/// on drop (the kernel also drops it if the process dies). The fleet name is
/// checked here, before any directory is created, so a caller that skipped
/// `load_fleet` cannot make it create a state dir outside the fleet root.
pub(crate) fn queue_lock(mur_home: &Path, fleet: &str) -> Result<std::fs::File> {
    use fs2::FileExt;
    if !valid_fleet_name(fleet) {
        bail!("invalid fleet name '{fleet}': use lowercase letters, digits, '-' or '_'");
    }
    let dir = store::state_dir(mur_home, fleet);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join(QUEUE_LOCK_FILE);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    file.lock_exclusive()
        .with_context(|| format!("lock {}", path.display()))?;
    Ok(file)
}

/// Which job a claim takes: the oldest queued one, or one named by id (the
/// job a one-shot `mur fleet run "<job>"` just enqueued).
#[derive(Clone, Copy)]
pub(crate) enum Pick<'a> {
    NextQueued,
    Id(&'a str),
}

/// Mark the picked job `running` and save it, under [`queue_lock`]. `None`
/// when nothing queued is left to claim: an empty queue, or the named job
/// was canceled (or claimed) first.
pub(crate) fn claim(mur_home: &Path, fleet: &str, pick: Pick<'_>) -> Result<Option<Job>> {
    claim_with(mur_home, fleet, pick, &mut || {})
}

/// [`claim`] with a hook run after the job is read, still under the lock, so
/// a test can attempt a cancel in that window. Production passes a no-op.
pub(crate) fn claim_with(
    mur_home: &Path,
    fleet: &str,
    pick: Pick<'_>,
    between: &mut dyn FnMut(),
) -> Result<Option<Job>> {
    let _lock = queue_lock(mur_home, fleet)?;
    // The raw store, not `next_queued`: its reconcile only relabels `running`
    // jobs, so it cannot change which queued job is oldest, and it reads the
    // fleet's channel, which would hold the lock (and a waiting cancel) for
    // as long as that read takes.
    let found = list_jobs_raw(mur_home, fleet)?.into_iter().find(|j| {
        j.status == JobStatus::Queued
            && match pick {
                Pick::NextQueued => true,
                Pick::Id(id) => j.id == id,
            }
    });
    let Some(mut job) = found else {
        return Ok(None);
    };
    between();
    job.status = JobStatus::Running;
    job.started_at = Some(chrono::Utc::now().to_rfc3339());
    save_job(mur_home, fleet, &job)?;
    Ok(Some(job))
}

/// What [`dequeue`] found.
#[derive(Debug)]
pub(crate) enum Dequeue {
    /// The job was still queued and is now saved `canceled`.
    Dequeued(Job),
    /// The job as it is on disk; never `queued`.
    Current(Job),
}

/// Cancel job `id` if it is still queued, under [`queue_lock`]; otherwise
/// hand back the job as it is now so the caller takes the running or the
/// finished path.
pub(crate) fn dequeue(mur_home: &Path, fleet: &str, id: &str) -> Result<Dequeue> {
    dequeue_with(mur_home, fleet, id, &mut || {})
}

/// [`dequeue`] with a hook run after the job is read, still under the lock,
/// so a test can attempt a claim in that window. Production passes a no-op.
pub(crate) fn dequeue_with(
    mur_home: &Path,
    fleet: &str,
    id: &str,
    between: &mut dyn FnMut(),
) -> Result<Dequeue> {
    let _lock = queue_lock(mur_home, fleet)?;
    let mut job = list_jobs_raw(mur_home, fleet)?
        .into_iter()
        .find(|j| j.id == id)
        .with_context(|| format!("job {id} disappeared while canceling"))?;
    if job.status != JobStatus::Queued {
        return Ok(Dequeue::Current(job));
    }
    between();
    job.status = JobStatus::Canceled;
    job.finished_at = Some(chrono::Utc::now().to_rfc3339());
    save_job(mur_home, fleet, &job)?;
    Ok(Dequeue::Dequeued(job))
}

#[cfg(test)]
#[path = "job_lock_tests.rs"]
mod tests;
