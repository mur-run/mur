//! Cancel text for a one-shot `mur fleet run` (running-job cancel design §6).
//!
//! The one-shot run hands the DAG the same halt signal the loop does
//! ([`super::control::halt_signal`]): the kill-switch first, then a cancel
//! naming the run's job, then the cost cap it wraps. The latch says whether
//! a cancel is what the executor halted on; this module turns that into the
//! job's `error` text. It also owns `mur fleet cancel` itself.

use std::path::Path;

use anyhow::{Result, bail};
use mur_common::fleet::{Job, JobStatus};

use super::jobs::{list_jobs, save_job};
use super::store;

/// The job's `error` when `mur fleet cancel` ended it. Shared with the loop,
/// so both surfaces say the same thing.
pub(super) const CANCEL_JOB_ERROR: &str = "canceled by `mur fleet cancel`";

/// The job's `error` when the router refused the `tasks/cancel` a job cancel
/// sent during planning: not a clean cancel, the turn may still be billing.
/// Shared with the loop.
pub(super) const PLANNING_CANCEL_REFUSED: &str = "canceled by `mur fleet cancel` while the router \
     was planning, but the router refused the cancel; its planning turn may still be running";

/// The halt a one-shot run hands the DAG: the kill-switch, a cancel naming
/// `job_id`, then the cost cap, which is wrapped, not replaced. No pause half:
/// a one-shot run has no checkpoint to resume from. `job_id: None` (a run
/// with no queued job) can never be cancelled.
pub(super) fn one_shot_halt(
    mur_home: &std::path::Path,
    name: &str,
    run_id: &str,
    job_id: Option<&str>,
    budget: Option<&std::sync::Arc<super::oneshot_budget::OneShotBudget>>,
) -> (
    crate::executor::dag::HaltSignal,
    super::control::CancelLatch,
) {
    let scope = super::control::HaltScope {
        run_id,
        job_id,
        pausable: false,
        inner: budget.map(|b| b.halt_signal()),
    };
    super::control::halt_signal(mur_home, name, scope)
}

/// Who stopped a one-shot run: the operator's cancel, the cost cap (#2083),
/// or the kill-switch. `cancelled` comes from the latch, read only while the
/// kill-switch is not engaged (Stop outranks Cancel), and the latch is set
/// only when the cancel decided the halt, so a cap that halted first keeps
/// its own text.
pub(super) fn stop_text(
    budget: Option<&super::oneshot_budget::OneShotBudget>,
    cancelled: bool,
) -> String {
    if cancelled {
        return CANCEL_JOB_ERROR.to_string();
    }
    match budget.filter(|b| b.tripped()) {
        Some(b) => b.stop_reason(),
        None => "stopped by `mur fleet stop`".to_string(),
    }
}

/// End a one-shot run whose router planning turn was halted. A cancel naming
/// the run's job (latched, kill-switch not engaged: Stop outranks Cancel)
/// closes the job as the loop does: `Canceled`, or `Failed` with an error
/// when the router refused the `tasks/cancel`. Anything else is a stop
/// (#2502, [`super::plan_halt::end_one_shot`]). The cancel request is removed
/// only once the job's outcome is saved.
pub(super) fn end_planning(
    mur_home: &std::path::Path,
    name: &str,
    halt: super::plan::PlanHalt,
    latch: &super::control::CancelLatch,
    job: Option<mur_common::fleet::Job>,
) -> anyhow::Result<()> {
    use super::plan::PlanHalt;
    let cancelled = latch.is_set() && !super::control::is_stopped(mur_home, name);
    let mut job = match job {
        Some(job) if cancelled => job,
        job => return super::plan_halt::end_one_shot(mur_home, name, halt, job),
    };
    // The run id is minted after planning, so none is recorded here.
    job.finished_at = Some(chrono::Utc::now().to_rfc3339());
    let refused = match &halt {
        PlanHalt::Stopped => {
            job.status = JobStatus::Canceled;
            job.error = Some(CANCEL_JOB_ERROR.to_string());
            None
        }
        PlanHalt::CancelRefused(e) => {
            job.status = JobStatus::Failed;
            job.error = Some(format!("{PLANNING_CANCEL_REFUSED}: {e:#}"));
            job.error.clone()
        }
    };
    super::jobs::save_job(mur_home, name, &job)?;
    clear_saved(latch, mur_home, name, &job);
    if let Some(text) = refused {
        anyhow::bail!("fleet '{name}': {text}");
    }
    println!("── fleet '{name}': {CANCEL_JOB_ERROR} while the router was planning ──");
    Ok(())
}

/// Remove the job's cancel request once its outcome is saved. A latch that
/// never fired leaves any request alone. Best-effort: the outcome is on disk,
/// and a leftover file only names a finished job.
pub(super) fn clear_saved(
    latch: &super::control::CancelLatch,
    mur_home: &std::path::Path,
    name: &str,
    job: &mur_common::fleet::Job,
) {
    if !latch.is_set() {
        return;
    }
    if let Err(error) = super::control::clear_cancel(mur_home, name, &job.id) {
        tracing::warn!(fleet = %name, job = %job.id, %error, "could not remove the cancel request");
    }
}

// ── `mur fleet cancel` (moved from jobs.rs) ──

/// Resolve `prefix` to exactly one cancelable job. Only `queued` jobs can be
/// canceled: a `running` one has a live child process that this command cannot
/// reach, and marking it terminal would only make the record lie.
/// ponytail: queued-only. Canceling a running job means killing its run —
/// `mur fleet stop` is the kill-switch for that today.
fn resolve_cancelable<'a>(jobs: &'a [Job], prefix: &str) -> Result<&'a Job> {
    if prefix.is_empty() {
        bail!("pass a job id (or a unique prefix of one)");
    }
    let matches: Vec<&Job> = jobs.iter().filter(|j| j.id.starts_with(prefix)).collect();
    match matches.as_slice() {
        [] => bail!("no job matching '{prefix}'"),
        [job] if job.status == JobStatus::Queued => Ok(job),
        [job] => bail!(
            "job {} is {}, not queued — only queued jobs can be canceled",
            &job.id[..job.id.len().min(8)],
            job.status.as_str()
        ),
        many => bail!(
            "'{prefix}' matches {} jobs — use a longer prefix",
            many.len()
        ),
    }
}

/// `mur fleet cancel <name> <id> [--yes]` — drop a queued job so no run picks
/// it up. Terminal and irreversible (there is no un-cancel), so it prompts for
/// y/N unless `yes` — same contract as `mur fleet delete`.
pub fn cmd_fleet_cancel(mur_home: &Path, fleet: &str, id_prefix: &str, yes: bool) -> Result<()> {
    let _ = store::load_fleet(mur_home, fleet)?;
    let jobs = list_jobs(mur_home, fleet)?;
    let mut job = resolve_cancelable(&jobs, id_prefix)?.clone();

    if !yes && !confirm_cancel(&job)? {
        println!("Aborted — job {} left queued.", short(&job.id));
        return Ok(());
    }

    job.status = JobStatus::Canceled;
    job.finished_at = Some(chrono::Utc::now().to_rfc3339());
    save_job(mur_home, fleet, &job)?;
    println!("Canceled job {} for fleet '{fleet}'.", job.id);
    Ok(())
}

/// Interactive y/N confirmation (skipped when `--yes`). Shows the job text so
/// an id prefix that resolved to the wrong job is visible before it is spent.
fn confirm_cancel(job: &Job) -> Result<bool> {
    use std::io::Write;
    let preview: String = job
        .text
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(60)
        .collect();
    print!(
        "Cancel queued job {} ({preview})? This cannot be undone. [y/N] ",
        short(&job.id)
    );
    std::io::stdout().flush()?;
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    Ok(matches!(input.trim().to_lowercase().as_str(), "y" | "yes"))
}

fn short(id: &str) -> &str {
    &id[..id.len().min(8)]
}

#[cfg(test)]
#[path = "cancel_tests.rs"]
mod tests;
