//! Fleet job queue — small YAML records under `~/.mur/fleet-state/<name>/jobs/`.
//! A job is a unit of work handed to a fleet by command; it becomes the goal
//! for one run. FIFO ordering is the UUIDv7 filename sort (no index file).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use mur_common::channel::{ChannelEvent, EventKind};
use mur_common::fleet::{Job, JobStatus, valid_fleet_name};

use super::store;

/// A `running` job with no live run is a zombie (#10: `019f69d8` sat `running`
/// for four days). If neither the channel nor anything else ever terminates it,
/// reconcile it to `failed` this long after `started_at` so it stops lying.
const RUNNING_GRACE_SECS: i64 = 6 * 60 * 60; // 6h

pub(crate) fn jobs_dir(mur_home: &Path, fleet: &str) -> PathBuf {
    store::state_dir(mur_home, fleet).join("jobs")
}

fn job_path(mur_home: &Path, fleet: &str, id: &str) -> PathBuf {
    jobs_dir(mur_home, fleet).join(format!("{id}.yaml"))
}

/// Write a new queued job and return it.
pub fn enqueue_job(mur_home: &Path, fleet: &str, text: &str, source: &str) -> Result<Job> {
    let job = Job {
        id: uuid::Uuid::now_v7().to_string(),
        text: text.to_string(),
        source: source.to_string(),
        status: JobStatus::Queued,
        created_at: chrono::Utc::now().to_rfc3339(),
        started_at: None,
        finished_at: None,
        run_id: None,
        result: None,
        error: None,
    };
    save_job(mur_home, fleet, &job)?;
    Ok(job)
}

/// [`save_job`] for paths that settle a job and must keep going (a loop
/// iteration's exit, a stop while paused). The write stays best-effort, but a
/// failure is reported instead of discarded, so the operator learns the YAML
/// no longer matches what the loop did. Returns whether the job was persisted.
///
/// Nothing restores the intended outcome afterwards. A broken store still
/// fails loudly at the next claim, whose own `save_job` propagates the error;
/// a record left `running` is only cleaned up later by [`reconcile_jobs`] —
/// from the channel's terminal event if there is one, otherwise as an orphan
/// marked `Failed` once `RUNNING_GRACE_SECS` have passed — never as the
/// `Canceled` / `Blocked` / `Done` this call meant to write.
pub fn save_job_or_warn(mur_home: &Path, fleet: &str, job: &Job) -> bool {
    match save_job(mur_home, fleet, job) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(fleet, job_id = %job.id, status = ?job.status, error = %format!("{error:#}"), "fleet job: settled state not saved");
            eprintln!("{}", save_failure_warning(fleet, job, &error));
            false
        }
    }
}

/// The operator-facing line for a settled job that could not be saved: names
/// the fleet, the job id, the status it should have had, and the error.
fn save_failure_warning(fleet: &str, job: &Job, error: &anyhow::Error) -> String {
    format!(
        "warning: fleet '{fleet}': job {} could not be saved as {:?} ({error:#}); its record may still show the old state",
        job.id, job.status
    )
}

/// Atomic write (temp + rename), matching `store::save_fleet`.
pub fn save_job(mur_home: &Path, fleet: &str, job: &Job) -> Result<()> {
    if !valid_fleet_name(fleet) {
        bail!("invalid fleet name '{fleet}': use lowercase letters, digits, '-' or '_'");
    }
    let dir = jobs_dir(mur_home, fleet);
    std::fs::create_dir_all(&dir).with_context(|| format!("create jobs dir {}", dir.display()))?;
    let path = job_path(mur_home, fleet, &job.id);
    let yaml = serde_yaml::to_string(job).context("serialize job")?;
    let tmp = path.with_extension("yaml.tmp");
    std::fs::write(&tmp, yaml).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("rename to {}", path.display()))?;
    Ok(())
}

/// The channel's terminal outcome for a run, read from its event log (#10):
/// the last `StateChange` event whose `to` is terminal, mapped to a job status.
/// `None` if the channel has no terminal StateChange yet (still working).
pub(crate) fn channel_terminal_status(events: &[ChannelEvent]) -> Option<JobStatus> {
    events
        .iter()
        .filter(|e| e.kind == EventKind::StateChange)
        .filter_map(|e| e.payload.get("to").and_then(|v| v.as_str()))
        .rev()
        .find_map(|to| match to {
            "completed" => Some(JobStatus::Done),
            "failed" => Some(JobStatus::Failed),
            "canceled" | "rejected" => Some(JobStatus::Canceled),
            _ => None,
        })
}

/// Decide the reconciled terminal status of a **running** job (#10), pure so it
/// is testable without touching the filesystem. Returns `Some((status, reason))`
/// when the job should be moved to a terminal state, `None` to leave it running.
///
/// Priority:
///  1. **Channel truth** — if the job's run drove a channel to a terminal
///     StateChange, adopt it (this is what `mur fleet run` also does, so a job
///     whose run crashed *after* the channel finished but *before* it stamped
///     the yaml still ends up correct).
///  0. **Paused** — a job the fleet's pause checkpoint names is left alone,
///     ahead of both rules below.
///  2. **Orphan staleness** — a job still `running` `RUNNING_GRACE_SECS` after
///     `started_at`, with no terminal channel signal, has no live run: its
///     process died (the four-day `019f69d8`). Mark `failed(orphaned)`.
pub(crate) fn reconcile_running(
    job: &Job,
    channel: Option<JobStatus>,
    now: chrono::DateTime<chrono::Utc>,
    paused: bool,
) -> Option<(JobStatus, String)> {
    if job.status != JobStatus::Running {
        return None;
    }
    // A paused run's job stays `Running` on purpose and its process is gone, so
    // both rules below would wrongly end it: channel truth (the pause writes no
    // terminal event, but an older iteration may have) and the 6h orphan check.
    // The caller has already matched the job to the checkpoint (pause/resume
    // design §5.5).
    if paused {
        return None;
    }
    if let Some(term) = channel {
        // Only adopt channel truth for a job that actually drove a run.
        if job.run_id.is_some() {
            let reason = match term {
                JobStatus::Failed => "run ended in channel state `failed`",
                JobStatus::Canceled => "run was canceled/rejected in channel",
                _ => "channel run completed",
            };
            return Some((term, reason.to_string()));
        }
    }
    // No terminal channel signal → orphan check against the grace window.
    let started = job
        .started_at
        .as_deref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc));
    if let Some(started) = started
        && (now - started).num_seconds() >= RUNNING_GRACE_SECS
    {
        return Some((
            JobStatus::Failed,
            format!(
                "orphaned: still `running` with no live run {}h after start (state machine reconcile)",
                RUNNING_GRACE_SECS / 3600
            ),
        ));
    }
    None
}

/// The id of the job a paused run of `fleet` holds, if the fleet is paused and
/// its checkpoint names one. Matching on the job id (not the run id) sidesteps
/// the per-iteration vs outer run id mismatch.
pub(crate) fn paused_job_id(mur_home: &Path, fleet: &str) -> Option<String> {
    let run_id = super::control::paused_run_id(mur_home, fleet)?;
    super::loop_run::checkpoint::load(mur_home, fleet, &run_id)
        .ok()
        .flatten()
        .and_then(|cp| cp.job_id)
}

/// Sweep a fleet's jobs and converge any zombie `running` records to their true
/// terminal state (#10). Called lazily by [`list_jobs`], so `mur fleet show`
/// and `mur fleet jobs` always report truth, and orphaned runs (crash/kill)
/// self-heal on the next read. Best-effort: channel-read/save failures leave the
/// job untouched rather than aborting the listing.
fn reconcile_jobs(mur_home: &Path, fleet: &str, jobs: &mut [Job]) {
    let running = jobs.iter().any(|j| j.status == JobStatus::Running);
    if !running {
        return;
    }
    // Resolve the fleet's channel once; skip channel-truth if unavailable.
    let channel_status = store::load_fleet(mur_home, fleet).ok().and_then(|f| {
        mur_channel::ChannelService::open(mur_home)
            .and_then(|svc| svc.load_events(&f.channel_id))
            .ok()
            .and_then(|evs| channel_terminal_status(&evs))
    });
    let now = chrono::Utc::now();
    let paused_job = paused_job_id(mur_home, fleet);
    for job in jobs.iter_mut() {
        let paused = paused_job.as_deref() == Some(job.id.as_str());
        if let Some((status, reason)) = reconcile_running(job, channel_status, now, paused) {
            job.status = status;
            if status == JobStatus::Failed || status == JobStatus::Canceled {
                job.error.get_or_insert(reason);
            }
            if job.finished_at.is_none() {
                job.finished_at = Some(now.to_rfc3339());
            }
            let _ = save_job(mur_home, fleet, job);
        }
    }
}

/// Jobs straight from the store, oldest-first, with no channel reconciliation.
/// `list_jobs` adds reconciliation on top; callers that already hold the
/// channel's events (the murmur fleet rail) use this to avoid re-parsing it.
pub(crate) fn list_jobs_raw(mur_home: &Path, fleet: &str) -> Result<Vec<Job>> {
    if !valid_fleet_name(fleet) {
        bail!("invalid fleet name '{fleet}': use lowercase letters, digits, '-' or '_'");
    }
    let dir = jobs_dir(mur_home, fleet);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut jobs = Vec::new();
    for entry in
        std::fs::read_dir(&dir).with_context(|| format!("read jobs dir {}", dir.display()))?
    {
        let entry = entry.context("read dir entry")?;
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "yaml") {
            let yaml = std::fs::read_to_string(&path)
                .with_context(|| format!("read {}", path.display()))?;
            let job: Job = serde_yaml::from_str(&yaml).context("deserialize job")?;
            jobs.push(job);
        }
    }
    // Sort by id (UUIDv7 = time order)
    jobs.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(jobs)
}

/// All jobs sorted oldest-first (UUIDv7 lexical sort == time order).
///
/// Reconciles zombie `running` jobs against the channel/orphan rules (#10)
/// before returning, so every caller (`fleet show`, `fleet jobs`) sees truth.
pub fn list_jobs(mur_home: &Path, fleet: &str) -> Result<Vec<Job>> {
    let mut jobs = list_jobs_raw(mur_home, fleet)?;
    // #10: converge zombie `running` records to their true terminal state.
    reconcile_jobs(mur_home, fleet, &mut jobs);
    Ok(jobs)
}

/// Next queued job (oldest first), or None.
pub fn next_queued(mur_home: &Path, fleet: &str) -> Result<Option<Job>> {
    let jobs = list_jobs(mur_home, fleet)?;
    Ok(jobs.into_iter().find(|j| j.status == JobStatus::Queued))
}

/// `mur fleet send <name> "<job>"` — enqueue a job (asynchronous).
pub fn cmd_fleet_send(mur_home: &Path, fleet: &str, text: &str) -> Result<()> {
    let _ = store::load_fleet(mur_home, fleet)?; // validates name + existence
    let job = enqueue_job(mur_home, fleet, text, "cli")?;
    println!(
        "Queued job {} for fleet '{fleet}'. Drain it with `mur fleet run {fleet}` (or the daemon).",
        job.id
    );
    Ok(())
}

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

/// Which jobs `mur fleet jobs` shows: all when `all`, else only non-terminal
/// (queued/running); further narrowed to one dispatch when `since` is set.
/// Pure so the filter is testable without capturing stdout.
///
/// Match is by PREFIX, not equality: a `--loop` run stamps each iteration's
/// job with `<run-id>-<iteration>` (`loop_run.rs`'s `opts.run_id`), so a
/// caller passing the handle `fleet_run` returned (the bare run id) must
/// still find every iteration it drove, not just an iteration-0 that happens
/// to equal it exactly.
fn visible_jobs<'a>(jobs: &'a [Job], all: bool, since: Option<&str>) -> Vec<&'a Job> {
    jobs.iter()
        .filter(|j| all || !j.status.is_terminal())
        .filter(|j| match since {
            None => true,
            Some(run_id) => j.run_id.as_deref().is_some_and(|r| r.starts_with(run_id)),
        })
        .collect()
}

/// `mur fleet jobs <name> [--all] [--since <run-id>]` — list jobs and their
/// status. `--since` scopes the listing to jobs driven by one dispatch's run
/// id (issue #1508: without it, a failure/success count from an unrelated
/// earlier dispatch is indistinguishable from the run the caller just fired).
pub fn cmd_fleet_jobs(mur_home: &Path, fleet: &str, all: bool, since: Option<&str>) -> Result<()> {
    let _ = store::load_fleet(mur_home, fleet)?;
    let jobs = list_jobs(mur_home, fleet)?;
    let shown = visible_jobs(&jobs, all, since);
    if shown.is_empty() {
        match since {
            Some(run_id) if !jobs.is_empty() => {
                println!(
                    "No jobs match run `{run_id}` — try `mur fleet jobs {fleet} --all` to see the full queue."
                );
            }
            _ => println!("No jobs. Queue one: mur fleet send {fleet} \"<job>\""),
        }
        return Ok(());
    }
    for j in shown {
        let short = &j.id[..j.id.len().min(8)];
        let status = j.status.as_str();
        let note = j.error.as_deref().or(j.result.as_deref()).unwrap_or("");
        let text = if j.text.chars().count() > 50 {
            format!("{}…", j.text.chars().take(49).collect::<String>())
        } else {
            j.text.clone()
        };
        println!("{short}  {status:<9}  {text}  {note}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_common::fleet::JobStatus;

    fn running_job(id: &str, started: &str) -> Job {
        Job {
            id: id.into(),
            text: "t".into(),
            source: "cli".into(),
            status: JobStatus::Running,
            created_at: started.into(),
            started_at: Some(started.into()),
            finished_at: None,
            run_id: Some("run-0".into()),
            result: None,
            error: None,
        }
    }

    /// A paused job survives both rules that would otherwise end it: a terminal
    /// channel state, and being older than the 6h orphan window.
    #[test]
    fn a_paused_job_is_left_alone_by_both_reconcile_rules() {
        let now = chrono::Utc::now();
        let old = (now - chrono::Duration::hours(24)).to_rfc3339();
        let job = running_job("j1", &old);
        assert_eq!(
            reconcile_running(&job, Some(JobStatus::Canceled), now, true),
            None,
            "channel truth must not cancel a paused job"
        );
        assert_eq!(
            reconcile_running(&job, None, now, true),
            None,
            "the 6h orphan rule must not fail a paused job"
        );
    }

    /// Negative control: the same job, not paused, is adopted / orphaned as
    /// before, so the test above is not satisfied by a function that always
    /// returns `None`.
    #[test]
    fn the_same_job_without_a_pause_is_still_adopted_and_orphaned() {
        let now = chrono::Utc::now();
        let old = (now - chrono::Duration::hours(24)).to_rfc3339();
        let job = running_job("j1", &old);
        let adopted = reconcile_running(&job, Some(JobStatus::Canceled), now, false);
        assert_eq!(adopted.map(|(s, _)| s), Some(JobStatus::Canceled));
        let orphaned = reconcile_running(&job, None, now, false);
        assert_eq!(orphaned.map(|(s, _)| s), Some(JobStatus::Failed));
    }

    /// End to end through `list_jobs`: the sentinel and the checkpoint's
    /// `job_id` are what mark the job paused, and the job is not rewritten.
    #[test]
    fn list_jobs_keeps_the_job_a_checkpoint_names_running() {
        use crate::cmd::fleet::loop_run::checkpoint::{self, CHECKPOINT_SCHEMA, Checkpoint};
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        crate::cmd::fleet::roster::touch_agents_for_test(h, &["pm", "mur"]);
        crate::cmd::fleet::create::cmd_fleet_create(
            h,
            "dev",
            vec!["pm".into()],
            None,
            Some("g".into()),
            None,
        )
        .unwrap();
        let old = (chrono::Utc::now() - chrono::Duration::hours(24)).to_rfc3339();
        let held = running_job("held", &old);
        let other = running_job("other", &old);
        save_job(h, "dev", &held).unwrap();
        save_job(h, "dev", &other).unwrap();
        checkpoint::save(
            h,
            &Checkpoint {
                schema: CHECKPOINT_SCHEMA,
                run_id: "r1".into(),
                iteration_run_id: "r1-0".into(),
                fleet: "dev".into(),
                iteration: 0,
                spent_usd: 0.0,
                active_elapsed_ms: 0,
                stuck_elapsed_ms: 0,
                start_seq: 0,
                job_id: Some("held".into()),
                goal_override: None,
                deadline_ms: 1,
                stuck_ms: None,
                cost_usd: None,
                hitl_unanswered: "defer".into(),
                target_cwd: None,
                procedure: vec![],
                paused_at: "t".into(),
                binary_version: "v".into(),
            },
        )
        .unwrap();
        std::fs::write(
            crate::cmd::fleet::control::paused_path(h, "dev"),
            "run_id: r1\nrequested_at: t\n",
        )
        .unwrap();
        let jobs = list_jobs(h, "dev").unwrap();
        let by_id = |id: &str| jobs.iter().find(|j| j.id == id).unwrap().status;
        assert_eq!(by_id("held"), JobStatus::Running);
        assert_eq!(
            by_id("other"),
            JobStatus::Failed,
            "an unrelated zombie still self-heals"
        );
    }

    #[test]
    fn visible_jobs_hides_terminal_unless_all() {
        let mk = |status| Job {
            id: "x".into(),
            text: "t".into(),
            source: "cli".into(),
            status,
            created_at: "now".into(),
            started_at: None,
            finished_at: None,
            run_id: None,
            result: None,
            error: None,
        };
        let jobs = vec![
            mk(JobStatus::Queued),
            mk(JobStatus::Running),
            mk(JobStatus::Done),
            mk(JobStatus::Failed),
        ];
        // default (all=false): only non-terminal jobs are shown
        let shown = visible_jobs(&jobs, false, None);
        assert_eq!(shown.len(), 2);
        assert!(shown.iter().all(|j| !j.status.is_terminal()));
        // --all: every job, including terminal
        assert_eq!(visible_jobs(&jobs, true, None).len(), 4);
    }

    /// #1508: `--since <run-id>` must isolate one dispatch's jobs from the
    /// rest of the queue, matching every `--loop` iteration (`<run>-<n>`) by
    /// prefix rather than requiring an exact run id.
    #[test]
    fn visible_jobs_since_filters_by_run_id_prefix() {
        let mk = |run_id: Option<&str>, status| Job {
            id: "x".into(),
            text: "t".into(),
            source: "cli".into(),
            status,
            created_at: "now".into(),
            started_at: None,
            finished_at: None,
            run_id: run_id.map(str::to_string),
            result: None,
            error: None,
        };
        let jobs = vec![
            mk(Some("fleet-dev-old"), JobStatus::Failed), // unrelated earlier dispatch
            mk(Some("fleet-dev-new"), JobStatus::Done),
            mk(Some("fleet-dev-new-1"), JobStatus::Failed), // --loop iteration of the new run
            mk(None, JobStatus::Queued),                    // not yet dispatched
        ];
        let since = visible_jobs(&jobs, true, Some("fleet-dev-new"));
        assert_eq!(
            since.len(),
            2,
            "must include the run and its iterations only"
        );
        assert!(
            since
                .iter()
                .all(|j| j.run_id.as_deref().unwrap().starts_with("fleet-dev-new"))
        );
        // The old dispatch's failure must not leak into a `--since` scoped view.
        assert!(
            !since
                .iter()
                .any(|j| j.status == JobStatus::Failed
                    && j.run_id.as_deref() == Some("fleet-dev-old"))
        );
    }

    #[test]
    fn enqueue_list_next_fifo_and_update() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let a = enqueue_job(home, "dev", "first", "cli").unwrap();
        let b = enqueue_job(home, "dev", "second", "cli").unwrap();
        assert_ne!(a.id, b.id);

        let all = list_jobs(home, "dev").unwrap();
        assert_eq!(all.len(), 2);
        // uuid v7 => creation order
        assert_eq!(all[0].text, "first");
        assert_eq!(all[1].text, "second");

        // oldest queued is `a`
        assert_eq!(next_queued(home, "dev").unwrap().unwrap().id, a.id);

        // mark `a` running => next_queued skips it
        let mut a2 = a.clone();
        a2.status = JobStatus::Running;
        save_job(home, "dev", &a2).unwrap();
        assert_eq!(next_queued(home, "dev").unwrap().unwrap().id, b.id);
    }

    #[test]
    fn invalid_fleet_name_refused() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(enqueue_job(tmp.path(), "../evil", "x", "cli").is_err());
    }

    #[test]
    fn list_empty_when_no_jobs_dir() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(list_jobs(tmp.path(), "dev").unwrap().is_empty());
    }

    #[test]
    fn send_requires_existing_fleet_then_enqueues() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        // no fleet yet → error
        assert!(cmd_fleet_send(home, "dev", "do it").is_err());
        crate::cmd::fleet::roster::touch_agents_for_test(home, &["pm", "mur"]);
        super::super::create::cmd_fleet_create(home, "dev", vec!["pm".into()], None, None, None)
            .unwrap();
        cmd_fleet_send(home, "dev", "do it").unwrap();
        let jobs = list_jobs(home, "dev").unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].text, "do it");
        assert_eq!(jobs[0].source, "cli");
        // jobs view runs without panicking on existing fleet
        cmd_fleet_jobs(home, "dev", true, None).unwrap();
    }

    #[test]
    fn cancel_only_queued_and_only_on_unambiguous_prefix() {
        let mk = |id: &str, status| Job {
            id: id.into(),
            text: "t".into(),
            source: "cli".into(),
            status,
            created_at: "now".into(),
            started_at: None,
            finished_at: None,
            run_id: None,
            result: None,
            error: None,
        };
        let jobs = vec![
            mk("019f0000-aaaa", JobStatus::Queued),
            mk("019f0000-bbbb", JobStatus::Queued),
            mk("abcd1234-cccc", JobStatus::Running),
        ];
        // unique prefix + queued → resolves
        assert_eq!(
            resolve_cancelable(&jobs, "019f0000-a").unwrap().id,
            "019f0000-aaaa"
        );
        // shared prefix → refuse rather than cancel the wrong one
        assert!(resolve_cancelable(&jobs, "019f").is_err());
        // running is not cancelable here (the run owns it)
        assert!(resolve_cancelable(&jobs, "abcd").is_err());
        assert!(resolve_cancelable(&jobs, "nope").is_err());
        assert!(resolve_cancelable(&jobs, "").is_err());
    }

    #[test]
    fn cancel_marks_job_terminal_so_next_queued_skips_it() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        crate::cmd::fleet::roster::touch_agents_for_test(home, &["pm", "mur"]);
        super::super::create::cmd_fleet_create(home, "dev", vec!["pm".into()], None, None, None)
            .unwrap();
        let a = enqueue_job(home, "dev", "first", "cli").unwrap();
        let b = enqueue_job(home, "dev", "second", "cli").unwrap();

        cmd_fleet_cancel(home, "dev", &a.id, true).unwrap();

        let canceled = list_jobs(home, "dev")
            .unwrap()
            .into_iter()
            .find(|j| j.id == a.id)
            .unwrap();
        assert_eq!(canceled.status, JobStatus::Canceled);
        assert!(canceled.finished_at.is_some());
        // the run picks up the next one, not the canceled one
        assert_eq!(next_queued(home, "dev").unwrap().unwrap().id, b.id);
        // already terminal → second cancel refused
        assert!(cmd_fleet_cancel(home, "dev", &a.id, true).is_err());
    }

    #[test]
    fn save_job_or_warn_persists_and_reports_success() {
        let tmp = tempfile::tempdir().unwrap();
        let mut job = running_job("abcd1234-save", "2026-01-01T00:00:00Z");
        job.status = JobStatus::Canceled;
        assert!(save_job_or_warn(tmp.path(), "dev", &job));
        let saved = list_jobs_raw(tmp.path(), "dev").unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].status, JobStatus::Canceled);
    }

    #[test]
    fn save_job_or_warn_reports_a_failed_write_instead_of_panicking() {
        let tmp = tempfile::tempdir().unwrap();
        // A file where the jobs directory must go makes `create_dir_all` fail.
        let dir = jobs_dir(tmp.path(), "dev");
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        std::fs::write(&dir, b"not a directory").unwrap();
        let mut job = running_job("abcd1234-fail", "2026-01-01T00:00:00Z");
        job.status = JobStatus::Canceled;
        assert!(!save_job_or_warn(tmp.path(), "dev", &job));
        // The warning printed for that failure names everything the operator
        // needs: fleet, job id, the status that was not saved, and the cause.
        let error = save_job(tmp.path(), "dev", &job).unwrap_err();
        let line = save_failure_warning("dev", &job, &error);
        assert!(line.starts_with("warning: fleet 'dev':"), "{line}");
        assert!(line.contains("abcd1234-fail"), "{line}");
        assert!(line.contains("Canceled"), "{line}");
        assert!(line.contains("create jobs dir"), "{line}");
    }
}
