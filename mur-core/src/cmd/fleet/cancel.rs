//! Cancel text for a one-shot `mur fleet run` (running-job cancel design §6).
//!
//! The one-shot run hands the DAG the same halt signal the loop does
//! ([`super::control::halt_signal`]): the kill-switch first, then a cancel
//! naming the run's job, then the cost cap it wraps. The latch says whether
//! a cancel is what the executor halted on; this module turns that into the
//! job's `error` text. It also owns `mur fleet cancel` itself.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use mur_common::fleet::{Job, JobStatus};

use super::jobs::list_jobs;
use super::loop_run::run_lock;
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

/// End a one-shot run halted during its router planning turn, pricing that
/// turn's `usage` as the run's job meter would (#2864). The planning turn is
/// the run's whole spend at this point; [`end_planning`] records it.
pub(super) fn end_planning_turn(
    mur_home: &Path,
    name: &str,
    fleet: &mur_common::fleet::Fleet,
    halt: super::plan::PlanHalt,
    latch: &super::control::CancelLatch,
    job: Option<Job>,
    usage: &crate::executor::dag::TokenUsage,
) -> Result<()> {
    let spent = super::oneshot_budget::OneShotBudget::router_spend(mur_home, fleet, usage);
    end_planning(mur_home, name, halt, latch, job, spent)
}

/// End a one-shot run whose router planning turn was halted. A cancel naming
/// the run's job (latched, kill-switch not engaged: Stop outranks Cancel)
/// closes the job as the loop does: `Canceled`, or `Failed` with an error
/// when the router refused the `tasks/cancel`. Anything else is a stop
/// (#2502, [`super::plan_halt::end_one_shot`]). The cancel request is removed
/// only once the job's outcome is saved. `spent_usd` is the halted planning
/// turn's priced usage, recorded on the job either way (#2864).
pub(super) fn end_planning(
    mur_home: &std::path::Path,
    name: &str,
    halt: super::plan::PlanHalt,
    latch: &super::control::CancelLatch,
    mut job: Option<mur_common::fleet::Job>,
    spent_usd: f64,
) -> anyhow::Result<()> {
    use super::plan::PlanHalt;
    // #2864: the halted planning turn is the run's whole spend, and no run
    // record exists yet, so the job is the only durable place it can land.
    if let Some(job) = job.as_mut() {
        job.record_spend(spent_usd);
    }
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

/// How long `mur fleet cancel` waits for the loop to close a running job. The
/// DAG polls the halt signal every second and cancels the member turn, so this
/// covers that cancel plus one yaml write (pause waits 120 s because it also
/// writes a checkpoint). Running-job cancel design §7.
pub const CANCEL_WAIT: Duration = Duration::from_secs(60);
/// How often the wait re-reads the job.
const CANCEL_POLL: Duration = Duration::from_millis(250);

/// Resolve `prefix` to exactly one cancelable job: `queued` (no run has it
/// yet) or `running` (a run may be able to end it, see [`running_verdict`]).
/// Anything else is refused, and so is a prefix matching more than one job.
fn resolve_cancelable<'a>(jobs: &'a [Job], prefix: &str) -> Result<&'a Job> {
    if prefix.is_empty() {
        bail!("pass a job id (or a unique prefix of one)");
    }
    let matches: Vec<&Job> = jobs.iter().filter(|j| j.id.starts_with(prefix)).collect();
    match matches.as_slice() {
        [] => bail!("no job matching '{prefix}'"),
        [job] if matches!(job.status, JobStatus::Queued | JobStatus::Running) => Ok(job),
        [job] => bail!(
            "job {} is {} — only queued or running jobs can be canceled",
            short(&job.id),
            job.status.as_str()
        ),
        many => bail!(
            "'{prefix}' matches {} jobs — use a longer prefix",
            many.len()
        ),
    }
}

/// Can a cancel request for running job `job_id` be honored? Only while a run
/// holds the fleet's run lock: with no live process nothing reads the
/// request. Pure, so each refusal is testable without a live run.
fn running_verdict(
    name: &str,
    job_id: &str,
    stopped: bool,
    held: bool,
    paused_job: Option<&str>,
) -> Result<()> {
    if stopped {
        bail!("fleet '{name}' is stopped; its run is already ending");
    }
    if held {
        return Ok(());
    }
    if paused_job == Some(job_id) {
        bail!(
            "job {} belongs to a paused run of fleet '{name}', which is not reading cancels — \
             `mur fleet resume {name}` first, or `mur fleet stop {name}`",
            short(job_id)
        );
    }
    bail!(
        "job {} reads `running` but no run of fleet '{name}' is live to cancel it — \
         `mur fleet jobs {name}` reconciles orphaned jobs",
        short(job_id)
    )
}

/// What `mur fleet cancel` did. Every variant is a success: the operator's
/// request was handled and the text says how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelReport {
    /// A queued job, marked `Canceled` before any run took it.
    Dequeued { id: String },
    /// A running job the loop closed as `Canceled`; the loop has moved on.
    Canceled { id: String },
    /// The job ended on its own before the cancel took effect.
    FinishedFirst {
        id: String,
        status: JobStatus,
        error: Option<String>,
    },
    /// [`CANCEL_WAIT`] elapsed with the job still running. The request stays;
    /// the run honors it when it next polls.
    StillRunning { id: String },
}

impl CancelReport {
    /// The operator-facing line, shared by the CLI and murmur.
    pub fn message(&self, name: &str) -> String {
        match self {
            Self::Dequeued { id } => format!("Canceled queued job {id} for fleet '{name}'."),
            Self::Canceled { id } => {
                format!("Canceled running job {id}; fleet '{name}' moves on to its next job.")
            }
            Self::FinishedFirst { id, status, error } => {
                let why = error
                    .as_deref()
                    .map(|e| format!(": {e}"))
                    .unwrap_or_default();
                format!(
                    "Job {id} finished before the cancel took effect ({}{why}).",
                    status.as_str()
                )
            }
            Self::StillRunning { id } => format!(
                "Cancel requested for job {id}, but it is still running after {}s; \
                 the run will honor it — check `mur fleet jobs {name}`.",
                CANCEL_WAIT.as_secs()
            ),
        }
    }
}

/// Resolve `id_prefix` in fleet `name` to the job a cancel would act on.
fn resolve(mur_home: &Path, name: &str, id_prefix: &str) -> Result<Job> {
    let _ = store::load_fleet(mur_home, name)?;
    let jobs = list_jobs(mur_home, name)?;
    Ok(resolve_cancelable(&jobs, id_prefix)?.clone())
}

/// Cancel the job `id_prefix` names, for callers that own the terminal
/// (murmur): `progress` gets the interim line, the report says what happened,
/// nothing is printed. Blocks up to [`CANCEL_WAIT`] for a running job, so
/// async callers must run it on a blocking thread.
pub fn cancel_job(
    mur_home: &Path,
    name: &str,
    id_prefix: &str,
    progress: &mut dyn FnMut(&str),
) -> Result<CancelReport> {
    let job = resolve(mur_home, name, id_prefix)?;
    cancel_resolved(mur_home, name, job, None, progress, CANCEL_WAIT)
}

/// The job began running after the operator confirmed canceling it as
/// `seen`, so the warning they agreed to was the wrong one. Nothing was
/// written; ask again with the running warning, then retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateChanged {
    pub id: String,
    pub seen: JobStatus,
    pub now: JobStatus,
}

impl std::fmt::Display for StateChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "job {} is now {} (it was {} when the cancel was confirmed); confirm again",
            short(&self.id),
            self.now.as_str(),
            self.seen.as_str()
        )
    }
}

impl std::error::Error for StateChanged {}

/// [`cancel_job`] for a UI that confirmed against a status it displayed:
/// a job that has started running since `seen` is refused with
/// [`StateChanged`] (downcast the error) instead of being stopped mid-work
/// under a queued-job warning. A job that finished meanwhile still reports
/// [`CancelReport::FinishedFirst`]; nothing is lost by saying so.
pub fn cancel_job_as_seen(
    mur_home: &Path,
    name: &str,
    id_prefix: &str,
    seen: JobStatus,
    progress: &mut dyn FnMut(&str),
) -> Result<CancelReport> {
    let job = resolve(mur_home, name, id_prefix)?;
    cancel_resolved(mur_home, name, job, Some(seen), progress, CANCEL_WAIT)
}

/// `resolved` was read before the y/N prompt, so a run may have claimed or
/// finished it since. Act on the job as it is on disk now: writing the stale
/// copy would overwrite a claim with `canceled` and report a dequeue while the
/// job runs on. The re-read, check and save of a queued job hold the queue
/// lock a claim also takes, so neither lands between the other's read and
/// save (#2883).
fn cancel_resolved(
    mur_home: &Path,
    name: &str,
    resolved: Job,
    seen: Option<JobStatus>,
    progress: &mut dyn FnMut(&str),
    wait: Duration,
) -> Result<CancelReport> {
    use super::job_lock::{Dequeue, dequeue};
    let job = match dequeue(mur_home, name, &resolved.id)? {
        Dequeue::Dequeued(job) => return Ok(CancelReport::Dequeued { id: job.id }),
        Dequeue::Current(job) => job,
    };
    if let Some(seen) = seen
        && seen != JobStatus::Running
        && job.status == JobStatus::Running
    {
        return Err(StateChanged {
            id: job.id,
            seen,
            now: job.status,
        }
        .into());
    }
    match job.status {
        // `dequeue` saves a queued job itself; it never hands one back.
        JobStatus::Queued | JobStatus::Running => {}
        JobStatus::Done | JobStatus::Failed => {
            return Ok(CancelReport::FinishedFirst {
                id: job.id,
                status: job.status,
                error: job.error,
            });
        }
        JobStatus::Blocked | JobStatus::Canceled => bail!(
            "job {} is now {} — only queued or running jobs can be canceled",
            short(&job.id),
            job.status.as_str()
        ),
    }
    running_verdict(
        name,
        &job.id,
        super::control::is_stopped(mur_home, name),
        run_lock::is_held(mur_home, name),
        super::jobs::paused_job_id(mur_home, name).as_deref(),
    )?;
    super::control::request_cancel(mur_home, name, &job.id)?;
    progress(&format!(
        "Canceling job {} of fleet '{name}'…",
        short(&job.id)
    ));
    wait_closed(mur_home, name, &job.id, wait)
}

/// Poll the job until the loop closes it, it ends on its own, or `wait` runs
/// out. A job that finished first has its request removed here: the operator's
/// process may, and the loop would only sweep it at its next claim.
fn wait_closed(mur_home: &Path, name: &str, id: &str, wait: Duration) -> Result<CancelReport> {
    let deadline = Instant::now() + wait;
    loop {
        // Look at the lock before the job: the run saves the job, then
        // releases the lock, so a released lock with the job still running
        // means the run exited without closing it.
        let held = run_lock::is_held(mur_home, name);
        let job = reload(mur_home, name, id)?;
        match job.status {
            JobStatus::Canceled => return Ok(CancelReport::Canceled { id: job.id }),
            JobStatus::Done | JobStatus::Failed => {
                super::control::clear_cancel(mur_home, name, id)?;
                return Ok(CancelReport::FinishedFirst {
                    id: job.id,
                    status: job.status,
                    error: job.error,
                });
            }
            _ if !held => bail!(
                "job {} is still `running` but fleet '{name}'s run has exited; \
                 check `mur fleet jobs {name}`",
                short(id)
            ),
            _ => {}
        }
        if Instant::now() >= deadline {
            return Ok(CancelReport::StillRunning { id: job.id });
        }
        std::thread::sleep(CANCEL_POLL);
    }
}

/// Read job `id` of fleet `name` as it is on disk now.
fn reload(mur_home: &Path, name: &str, id: &str) -> Result<Job> {
    super::jobs::list_jobs_raw(mur_home, name)?
        .into_iter()
        .find(|j| j.id == id)
        .with_context(|| format!("job {id} disappeared while canceling"))
}

/// `mur fleet cancel <name> <id> [--yes]`. A queued job is dropped so no run
/// picks it up; a running one is asked to end and this waits for the answer.
/// Irreversible either way, so it prompts for y/N unless `yes` — same contract
/// as `mur fleet delete`. Under murmur's null stdin the prompt reads EOF and
/// aborts, the safe default.
pub fn cmd_fleet_cancel(mur_home: &Path, fleet: &str, id_prefix: &str, yes: bool) -> Result<()> {
    let job = resolve(mur_home, fleet, id_prefix)?;
    if !yes && !confirm_cancel(&job)? {
        println!(
            "Aborted — job {} left {}.",
            short(&job.id),
            job.status.as_str()
        );
        return Ok(());
    }
    let report = cancel_resolved(
        mur_home,
        fleet,
        job,
        None,
        &mut |line| println!("{line}"),
        CANCEL_WAIT,
    )?;
    println!("{}", report.message(fleet));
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
        "Cancel {} job {} ({preview})? This cannot be undone. [y/N] ",
        job.status.as_str(),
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
