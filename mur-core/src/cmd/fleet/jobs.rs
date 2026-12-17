//! Fleet job queue — small YAML records under `~/.mur/fleet-state/<name>/jobs/`.
//! A job is a unit of work handed to a fleet by command; it becomes the goal
//! for one run. FIFO ordering is the UUIDv7 filename sort (no index file).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use mur_common::channel::{ChannelEvent, EventKind};
use mur_common::fleet::{Job, JobStatus, valid_fleet_name};

use super::store;

/// A job left `running` can be a zombie (#10: `019f69d8` sat `running` for four
/// days). When reconcile reaches the age check (the job is not paused and no
/// channel terminal status was adopted for it), it marks the job `failed` once
/// this long has passed since `started_at`. This is an age heuristic: it does
/// not check whether a run is still alive, so a live run that reaches the age
/// check past this age is marked too.
pub(crate) const RUNNING_GRACE_SECS: i64 = 6 * 60 * 60; // 6h

/// Test-only: how far past `RUNNING_GRACE_SECS` a job's start is backdated so
/// reconcile treats it as stale without racing the clock at the boundary.
#[cfg(test)]
pub(crate) const PAST_GRACE_MARGIN_SECS: i64 = 60;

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
        spent_usd: None,
    };
    save_job(mur_home, fleet, &job)?;
    Ok(job)
}

pub(super) use super::save_warn::save_job_or_warn;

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

/// Map a channel `StateChange` target to the job status it ends a run in, or
/// `None` for a non-terminal target.
fn terminal_job_status(to: &str) -> Option<JobStatus> {
    match to {
        "completed" => Some(JobStatus::Done),
        "failed" => Some(JobStatus::Failed),
        "canceled" | "rejected" => Some(JobStatus::Canceled),
        _ => None,
    }
}

/// Each run's terminal outcome in the channel's event log (#10), built in one
/// pass: for every run id, the last `StateChange` stamped with that run whose
/// `to` is terminal, mapped to a job status. A run with no terminal
/// StateChange yet (still working) has no entry.
///
/// A fleet channel is shared by every run, so a job may only adopt its *own*
/// run's entry: without that, a job re-entered after a resume (`Running`,
/// already carrying its run id) would adopt an earlier run's `completed` and
/// be closed while it runs on. A terminal event written without a run id is
/// never keyed; such a job falls through to the orphan check instead.
///
/// One map serves every job, so reconciling J jobs against E events stays
/// O(J + E) rather than one scan per job.
pub(crate) fn run_terminal_statuses(events: &[ChannelEvent]) -> HashMap<String, JobStatus> {
    let mut out = HashMap::new();
    for e in events.iter().filter(|e| e.kind == EventKind::StateChange) {
        let Some(run) = e.payload.get("run_id").and_then(|v| v.as_str()) else {
            continue;
        };
        if let Some(status) = e
            .payload
            .get("to")
            .and_then(|v| v.as_str())
            .and_then(terminal_job_status)
        {
            out.insert(run.to_string(), status);
        }
    }
    out
}

/// The channel's last terminal outcome regardless of run — test-only. Real
/// callers must key by run id via [`run_terminal_statuses`]; an unfiltered
/// read is the cross-run bug the map exists to prevent.
#[cfg(test)]
pub(crate) fn any_run_terminal_status(events: &[ChannelEvent]) -> Option<JobStatus> {
    events
        .iter()
        .filter(|e| e.kind == EventKind::StateChange)
        .filter_map(|e| e.payload.get("to").and_then(|v| v.as_str()))
        .rev()
        .find_map(terminal_job_status)
}

/// Decide the reconciled terminal status of a **running** job (#10), pure so it
/// is testable without touching the filesystem. Returns `Some((status, reason))`
/// when the job should be moved to a terminal state, `None` to leave it running.
///
/// Rules, in order:
///  1. **Paused** — a job the fleet's pause checkpoint names is left alone.
///  2. **Channel state** — if the job has a `run_id` and `channel` carries a
///     recognised terminal status, adopt it. The caller looks `channel` up in
///     [`run_terminal_statuses`] by this job's `run_id`, so another
///     run's terminal state never ends it; it covers a run that crashed after the
///     channel finished but before it stamped the yaml.
///  3. **Orphan staleness** — otherwise, if `started_at` parses and is
///     `RUNNING_GRACE_SECS` old, the orphan heuristic marks it
///     `failed(orphaned)` (the four-day `019f69d8`). This is age only: it does
///     not confirm the run is gone, so a run still alive past the grace
///     period is marked too.
///  4. Otherwise leave it `running`. An unparsable `started_at` only defeats
///     rule 3; it does not stop rule 2.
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
    // both rules below would wrongly end it: the channel rule (the pause writes no
    // terminal event, but an older iteration may have) and the 6h orphan check.
    // The caller has already matched the job to the checkpoint (pause/resume
    // design §5.5).
    if paused {
        return None;
    }
    if let Some(term) = channel {
        // Only adopt the fleet channel's last terminal state for a job that drove a run.
        if job.run_id.is_some() {
            let reason = match term {
                JobStatus::Failed => "run ended in channel state `failed`",
                JobStatus::Canceled => "run was canceled/rejected in channel",
                _ => "channel run completed",
            };
            return Some((term, reason.to_string()));
        }
    }
    // No channel terminal status adopted (none read, channel unavailable, or the
    // job has no run_id) → orphan check against the grace window.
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
                "orphaned: still `running` at least {}h after start; no channel terminal status adopted; age heuristic, run liveness not checked (state machine reconcile)",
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

/// Sweep a fleet's jobs and move zombie `running` records to a terminal state
/// (#10). Called lazily by [`list_jobs`], so `mur fleet show` and
/// `mur fleet jobs` usually stop showing a run that is gone. This is a
/// best-effort cleanup, not a guarantee of correctness: see [`reconcile_running`] for
/// which records it leaves alone. A failed channel read only skips the
/// channel rule. A failed save is ignored, so the listing still shows the
/// reconciled status while the YAML keeps the old one, and the next read
/// reconciles afresh: by then the pause state or the channel may have changed,
/// so the outcome can differ.
fn reconcile_jobs(mur_home: &Path, fleet: &str, jobs: &mut [Job]) {
    let running = jobs.iter().any(|j| j.status == JobStatus::Running);
    if !running {
        return;
    }
    // Load the fleet's channel once; skip the channel rule if unavailable.
    let events = store::load_fleet(mur_home, fleet).ok().and_then(|f| {
        mur_channel::ChannelService::open(mur_home)
            .and_then(|svc| svc.load_events(&f.channel_id))
            .ok()
    });
    let terminals = events.as_deref().map(run_terminal_statuses);
    let now = chrono::Utc::now();
    let paused_job = paused_job_id(mur_home, fleet);
    for job in jobs.iter_mut() {
        if job.status != JobStatus::Running {
            continue;
        }
        let paused = paused_job.as_deref() == Some(job.id.as_str());
        // Keyed by the job's own run; a job without a run id adopts nothing.
        let channel_status = match (&terminals, job.run_id.as_deref()) {
            (Some(map), Some(run)) if !paused => map.get(run).copied(),
            _ => None,
        };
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
/// before returning. Best-effort: see [`reconcile_jobs`] for what it can miss,
/// and note its saves can fail, leaving the YAML behind the returned list.
pub fn list_jobs(mur_home: &Path, fleet: &str) -> Result<Vec<Job>> {
    let mut jobs = list_jobs_raw(mur_home, fleet)?;
    // #10: best-effort move of zombie `running` records to a terminal state.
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
            spent_usd: None,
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

    /// Open question 1 of the running-job cancel design: a job re-entered after
    /// a resume is `Running` while already carrying the `run_id` its pause
    /// stamped, and the checkpoint that shielded it is gone. A terminal state
    /// some OTHER run left in the fleet channel must not end it; only a
    /// terminal event of its own run may.
    #[test]
    fn a_resumed_job_ignores_another_runs_terminal_state() {
        use mur_common::channel::{ChannelActor, ChannelState};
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
        let svc = mur_channel::ChannelService::open(h).unwrap();
        let end = |state, run: &str| {
            svc.transition("fleet-dev", state, ChannelActor::System, Some(run))
                .unwrap();
        };
        // An earlier run finished; then this run's iteration was paused and resumed.
        end(ChannelState::Working, "earlier");
        end(ChannelState::Completed, "earlier");
        let now = chrono::Utc::now().to_rfc3339();
        let mut resumed = running_job("resumed", &now);
        resumed.run_id = Some("r1-0".into());
        save_job(h, "dev", &resumed).unwrap();
        let status = |h: &Path| {
            list_jobs(h, "dev")
                .unwrap()
                .into_iter()
                .find(|j| j.id == "resumed")
                .unwrap()
                .status
        };
        assert_eq!(
            status(h),
            JobStatus::Running,
            "another run's `completed` must not end a resumed job"
        );
        // Negative control: its own run's terminal state is still adopted.
        end(ChannelState::Working, "r1-0");
        end(ChannelState::Canceled, "r1-0");
        assert_eq!(status(h), JobStatus::Canceled);
    }

    /// A fleet channel to write StateChanges into, plus its service.
    fn fleet_channel() -> (tempfile::TempDir, mur_channel::ChannelService) {
        let home = tempfile::tempdir().unwrap();
        crate::cmd::fleet::roster::touch_agents_for_test(home.path(), &["pm", "mur"]);
        crate::cmd::fleet::create::cmd_fleet_create(
            home.path(),
            "dev",
            vec!["pm".into()],
            None,
            Some("g".into()),
            None,
        )
        .unwrap();
        let svc = mur_channel::ChannelService::open(home.path()).unwrap();
        (home, svc)
    }

    /// The map keys each run to its own last terminal state: a terminal event
    /// without a run id is never keyed, and a later event of another run does
    /// not overwrite a run's own outcome.
    #[test]
    fn run_terminal_statuses_keys_each_run_to_its_own_outcome() {
        use mur_common::channel::{ChannelActor, ChannelState};
        let (_home, svc) = fleet_channel();
        let t = |state, run: Option<&str>| {
            svc.transition("fleet-dev", state, ChannelActor::System, run)
                .unwrap();
        };
        t(ChannelState::Working, None);
        t(ChannelState::Completed, None); // no run id: never keyed
        t(ChannelState::Working, Some("a"));
        t(ChannelState::Failed, Some("a"));
        t(ChannelState::Working, Some("b"));
        t(ChannelState::Completed, Some("b")); // later, other run
        t(ChannelState::Working, Some("c")); // still working: no entry
        let events = svc.load_events("fleet-dev").unwrap();
        let map = run_terminal_statuses(&events);
        assert_eq!(map.get("a"), Some(&JobStatus::Failed));
        assert_eq!(map.get("b"), Some(&JobStatus::Done));
        assert_eq!(map.get("c"), None);
        assert_eq!(
            map.len(),
            2,
            "the run-less terminal event is not keyed: {map:?}"
        );
        // The unfiltered read sees the newest terminal event of any run.
        assert_eq!(any_run_terminal_status(&events), Some(JobStatus::Done));
    }

    /// Within one run the *last* terminal event wins: a run that failed, was
    /// resumed, and then completed is `Done`, not stuck on its first outcome.
    #[test]
    fn run_terminal_statuses_takes_a_runs_last_terminal_event() {
        use mur_common::channel::{ChannelActor, ChannelState};
        let (_home, svc) = fleet_channel();
        for state in [
            ChannelState::Working,
            ChannelState::Failed,
            ChannelState::Working,
            ChannelState::Completed,
        ] {
            svc.transition("fleet-dev", state, ChannelActor::System, Some("a"))
                .unwrap();
        }
        let events = svc.load_events("fleet-dev").unwrap();
        assert_eq!(
            run_terminal_statuses(&events).get("a"),
            Some(&JobStatus::Done)
        );
    }

    /// A running job with no run id adopts no channel state, even when the
    /// channel ended; it is only ever closed by the orphan rule.
    #[test]
    fn a_job_without_run_id_falls_through_to_the_orphan_rule() {
        use mur_common::channel::{ChannelActor, ChannelState};
        let (home, svc) = fleet_channel();
        let h = home.path();
        svc.transition(
            "fleet-dev",
            ChannelState::Working,
            ChannelActor::System,
            Some("r"),
        )
        .unwrap();
        svc.transition(
            "fleet-dev",
            ChannelState::Completed,
            ChannelActor::System,
            Some("r"),
        )
        .unwrap();
        let fresh = chrono::Utc::now().to_rfc3339();
        let stale = (chrono::Utc::now()
            - chrono::Duration::seconds(RUNNING_GRACE_SECS + PAST_GRACE_MARGIN_SECS))
        .to_rfc3339();
        for (id, started) in [("fresh", &fresh), ("stale", &stale)] {
            let mut j = running_job(id, started);
            j.run_id = None;
            save_job(h, "dev", &j).unwrap();
        }
        let jobs = list_jobs(h, "dev").unwrap();
        let get = |id: &str| jobs.iter().find(|j| j.id == id).unwrap();
        assert_eq!(get("fresh").status, JobStatus::Running);
        assert_eq!(
            get("stale").status,
            JobStatus::Failed,
            "orphan rule still applies"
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
            spent_usd: None,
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
            spent_usd: None,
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
}
