//! Fleet management Tauri commands for MUR Hub.

use std::path::PathBuf;

use mur_channel::ChannelService;
use mur_common::channel::{ChannelEvent, EventKind};
use mur_common::fleet::{Job, JobStatus};
use mur_common::parallel::ParallelConfig;
use mur_core::cmd::fleet::{
    cancel, control, create, delete, export, import, jobs, labels, loop_run, roster, run, settings,
    store,
};
use serde::Serialize;
use tauri::Emitter;

use crate::mur_home_path;

#[derive(Serialize, Clone)]
pub struct FleetSummary {
    pub name: String,
    pub display_name: String,
    pub goal: String,
    pub member_count: usize,
    pub active_jobs: usize,
    pub stopped: bool,
    pub running: bool,
    /// `"none" | "pausing" | "paused"` (pause/resume design §5.5).
    pub pause: &'static str,
    /// Label ids, primary first. Empty means the fleet is ungrouped.
    pub labels: Vec<String>,
}

/// One label as the Hub renders it: id, display text, optional color, and how
/// many fleets carry it (for the chip's count badge).
#[derive(Serialize, Clone)]
pub struct LabelView {
    pub id: String,
    pub display: String,
    pub color: Option<String>,
    pub fleet_count: usize,
}

#[derive(Serialize, Clone)]
pub struct FleetLoopView {
    pub trigger: String,
    /// Legacy loop.deadline string, kept only so the panel's stale row (if
    /// this fleet has not migrated to `limits:`) can show it. The bounds a
    /// user edits now live in `FleetDetail.limits`.
    pub deadline: String,
    pub done_when: String,
    pub last_run: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct ParallelSummaryView {
    pub mode: String,
    pub track_count: usize,
    pub target_file: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct FleetDetail {
    pub name: String,
    pub display_name: String,
    pub goal: String,
    pub router: String,
    pub members: Vec<String>,
    pub channel_id: String,
    pub stopped: bool,
    /// `"none" | "pausing" | "paused"`, as in [`FleetSummary::pause`].
    pub pause: &'static str,
    /// `mur fleet pause` would act now: a live run holds the lock. Not
    /// `FleetSummary::running`, which counts jobs and so misses goal loops.
    pub pausable: bool,
    pub loop_cfg: Option<FleetLoopView>,
    pub parallel_summary: Option<ParallelSummaryView>,
    /// The Hub renders what the CLI resolves (spec §10): every execution
    /// bound in force for this fleet, with its source.
    pub limits: crate::limits::LimitsView,
    /// The most recent guard stop on this fleet's channel, regardless of
    /// which run wrote it — surfaced so a user who never opens Jobs still
    /// sees why the loop is not running.
    pub last_stop: Option<StopInfo>,
}

/// A guard stop, read back from the fleet channel's `state-change` event
/// (`loop_run::emit_stop_event`). `run_id` is the event's own run id, which
/// for an iteration is `{loop_run_id}-{n}` — `stop_of` matches a query run id
/// against either form.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct StopInfo {
    pub stop_reason: String,
    pub remedy: Option<String>,
    pub at: String,
    pub run_id: String,
}

fn stop_info_from(ev: &ChannelEvent) -> Option<StopInfo> {
    let reason = ev.payload.get("stop_reason")?.as_str()?.to_string();
    Some(StopInfo {
        stop_reason: reason,
        remedy: ev
            .payload
            .get("remedy")
            .and_then(|v| v.as_str())
            .map(String::from),
        at: ev.ts.to_rfc3339(),
        run_id: ev
            .payload
            .get("run_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
    })
}

/// The stop event for `run_id`, or for the loop run it was an iteration of
/// (an iteration's run id is named `{loop_run_id}-{n}`, step 5 of the
/// execution-limits spec). Newest-first so a re-run after a stop is not
/// shadowed by the earlier one.
pub(crate) fn stop_of(events: &[ChannelEvent], run_id: &str) -> Option<StopInfo> {
    events
        .iter()
        .rev()
        .filter(|e| e.kind == EventKind::StateChange)
        .find_map(|e| {
            let ev_run_id = e.payload.get("run_id")?.as_str()?;
            if ev_run_id == run_id || run_id.starts_with(&format!("{ev_run_id}-")) {
                stop_info_from(e)
            } else {
                None
            }
        })
}

/// The most recent guard stop on the channel, independent of which run wrote
/// it — for `FleetDetail.last_stop`, which is about the fleet, not one job.
fn newest_stop(events: &[ChannelEvent]) -> Option<StopInfo> {
    events
        .iter()
        .rev()
        .filter(|e| e.kind == EventKind::StateChange)
        .find_map(stop_info_from)
}

/// Best-effort: a fleet's channel events, or empty if the channel cannot be
/// opened/read (never fatal — stop reasons are supplementary, not load-bearing).
fn channel_events(mur_home: &std::path::Path, channel_id: &str) -> Vec<ChannelEvent> {
    ChannelService::open(mur_home)
        .and_then(|svc| svc.load_events(channel_id))
        .unwrap_or_default()
}

fn parallel_summary_view(cfg: &ParallelConfig) -> ParallelSummaryView {
    ParallelSummaryView {
        mode: match cfg.mode {
            mur_common::parallel::ParallelMode::Speculative => "speculative".to_string(),
            mur_common::parallel::ParallelMode::Partition => "partition".to_string(),
        },
        track_count: cfg.tracks.len(),
        target_file: cfg.partition.as_ref().map(|p| p.target_file.clone()),
    }
}

/// Read fleet's `.last_run` auto-run sentinel (unix seconds, written by
/// `mur-daemon`'s `fleet_tick`) format it RFC3339, if present.
fn read_last_run_rfc3339(mur_home: &std::path::Path, name: &str) -> Option<String> {
    let secs: i64 = std::fs::read_to_string(store::fleet_dir(mur_home, name).join(".last_run"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    chrono::DateTime::from_timestamp(secs, 0).map(|dt| dt.to_rfc3339())
}

#[derive(Serialize, Clone)]
pub struct JobRow {
    pub id: String,
    pub text: String,
    pub source: String,
    pub status: String,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub run_id: Option<String>,
    pub result: Option<String>,
    pub error: Option<String>,
    /// From the channel's stop event for this row's `run_id`, when the loop
    /// stopped on a guard rather than converging.
    pub stop_reason: Option<String>,
    pub remedy: Option<String>,
}

fn job_to_row(job: Job) -> JobRow {
    JobRow {
        id: job.id,
        text: job.text,
        source: job.source,
        status: job.status.as_str().to_string(),
        created_at: job.created_at,
        started_at: job.started_at,
        finished_at: job.finished_at,
        run_id: job.run_id,
        result: job.result,
        error: job.error,
        stop_reason: None,
        remedy: None,
    }
}

fn display(name: &str, display_name: &str) -> String {
    if display_name.is_empty() {
        name.to_string()
    } else {
        display_name.to_string()
    }
}

// ── Tauri commands ────────────────────────────────────────────────────────────

#[tauri::command]
pub fn fleet_list() -> Result<Vec<FleetSummary>, String> {
    let home = mur_home_path();
    let names = store::list_fleets(&home).map_err(|e| e.to_string())?;
    let registry = labels::load(&home);
    let mut summaries = Vec::new();
    for name in names {
        if let Ok(fleet) = store::load_fleet(&home, &name) {
            let active_jobs = jobs::list_jobs(&home, &name)
                .unwrap_or_default()
                .iter()
                .filter(|j| !j.status.is_terminal())
                .count();
            let stopped = control::is_stopped(&home, &name);
            summaries.push(FleetSummary {
                name: fleet.name.clone(),
                display_name: display(&fleet.name, &fleet.display_name),
                goal: fleet.goal.clone(),
                member_count: fleet.members.len(),
                active_jobs,
                stopped,
                // A goal-mode loop queues no job but holds the run lock.
                running: !stopped && (active_jobs > 0 || crate::fleet_pause::pausable(&name)),
                pause: crate::fleet_pause::phase_str(&name),
                labels: registry.labels_of(&fleet.name).to_vec(),
            });
        }
    }
    Ok(summaries)
}

/// Every known label, in registry order, with its fleet count.
#[tauri::command]
pub fn fleet_labels_list() -> Result<Vec<LabelView>, String> {
    let home = mur_home_path();
    let registry = labels::load(&home);
    Ok(registry
        .labels
        .iter()
        .map(|l| LabelView {
            id: l.id.clone(),
            display: l.display_or_id().to_string(),
            color: l.color.clone(),
            fleet_count: registry.fleet_count(&l.id),
        })
        .collect())
}

#[tauri::command]
pub fn fleet_label_create(
    id: String,
    display: String,
    color: Option<String>,
) -> Result<(), String> {
    let home = mur_home_path();
    labels::create_label(&home, &id, &display, color).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn fleet_label_rename(id: String, display: String) -> Result<(), String> {
    let home = mur_home_path();
    labels::rename_label(&home, &id, &display).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn fleet_label_delete(id: String) -> Result<(), String> {
    let home = mur_home_path();
    labels::delete_label(&home, &id).map_err(|e| e.to_string())
}

/// Replace a fleet's labels. `ids[0]` becomes the primary — the group it is
/// listed under.
#[tauri::command]
pub fn fleet_set_labels(name: String, ids: Vec<String>) -> Result<(), String> {
    let home = mur_home_path();
    labels::set_labels(&home, &name, ids).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn fleet_detail(name: String) -> Result<FleetDetail, String> {
    let home = mur_home_path();
    let fleet = store::load_fleet(&home, &name).map_err(|e| e.to_string())?;
    let stopped = control::is_stopped(&home, &name);
    let loop_cfg = fleet.loop_cfg.as_ref().map(|l| FleetLoopView {
        trigger: l.trigger.clone(),
        deadline: l.deadline.clone(),
        done_when: l.done_when.clone(),
        last_run: read_last_run_rfc3339(&home, &name),
    });
    let parallel_summary = fleet.parallel.as_ref().map(parallel_summary_view);
    let limits = crate::limits::resolve_in(&home, "fleet", Some(&name));
    let last_stop = newest_stop(&channel_events(&home, &fleet.channel_id));
    Ok(FleetDetail {
        name: fleet.name.clone(),
        display_name: display(&fleet.name, &fleet.display_name),
        goal: fleet.goal.clone(),
        router: fleet.router_or_concierge().to_string(),
        members: fleet.members.clone(),
        channel_id: fleet.channel_id.clone(),
        stopped,
        pause: crate::fleet_pause::phase_str(&name),
        pausable: crate::fleet_pause::pausable(&name),
        loop_cfg,
        parallel_summary,
        limits,
        last_stop,
    })
}

#[tauri::command]
pub fn fleet_create(
    name: String,
    members: Vec<String>,
    router: Option<String>,
    goal: String,
    parallel: Option<ParallelConfig>,
) -> Result<(), String> {
    let home = mur_home_path();
    create::cmd_fleet_create(&home, &name, members, router, Some(goal), parallel)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn fleet_delete(name: String) -> Result<(), String> {
    let home = mur_home_path();
    // yes: true — Hub already confirmed user via JS confirm()
    delete::cmd_fleet_delete(&home, &name, true).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn fleet_stop(name: String) -> Result<(), String> {
    let home = mur_home_path();
    control::cmd_fleet_stop(&home, &name).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn fleet_start(name: String) -> Result<(), String> {
    let home = mur_home_path();
    control::cmd_fleet_start(&home, &name).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn fleet_run(name: String, worktree: bool, app: tauri::AppHandle) -> Result<(), String> {
    let home = mur_home_path();
    let fleet_name = name.clone();
    // cmd_fleet_run is async but does blocking I/O internally (UnixStream dial).
    // Use spawn_blocking with a dedicated runtime so tokio worker threads aren't tied up.
    tokio::task::spawn_blocking(move || {
        let ok = tokio::runtime::Runtime::new()
            .expect("fleet run runtime")
            .block_on(run::cmd_fleet_run(
                &home,
                &fleet_name,
                run::FleetRunOptions {
                    force_worktree: worktree,
                    ..Default::default()
                },
            ))
            .is_ok();
        let _ = app.emit(
            "fleet:run_done",
            serde_json::json!({ "name": fleet_name, "ok": ok }),
        );
    });
    Ok(())
}

#[tauri::command]
pub async fn fleet_run_loop(name: String, app: tauri::AppHandle) -> Result<(), String> {
    let home = mur_home_path();
    let fleet_name = name.clone();
    tokio::task::spawn_blocking(move || {
        let ok = tokio::runtime::Runtime::new()
            .expect("fleet run loop runtime")
            .block_on(loop_run::cmd_fleet_run_loop(
                &home,
                &fleet_name,
                None,
                None,
                None,
                None,
                None,
                // The Hub has no target directory to offer here, and a GUI
                // process's own cwd is not one (#1607): leave the loop
                // unrouted, as the daemon's scheduled loop does.
                None,
            ))
            .is_ok();
        let _ = app.emit(
            "fleet:run_done",
            serde_json::json!({ "name": fleet_name, "ok": ok }),
        );
    });
    Ok(())
}

#[tauri::command]
pub fn fleet_set_loop(
    name: String,
    trigger: Option<String>,
    done_when: Option<String>,
) -> Result<(), String> {
    let home = mur_home_path();
    settings::cmd_fleet_set_loop(&home, &name, trigger, None, None, None, done_when, None)
        .map_err(|e| e.to_string())
}

/// The next `count` fire times for a 5-field cron expression, formatted in the
/// machine's local time.
///
/// Deliberately routed through `mur_agent_runtime::scheduler` rather than a
/// JavaScript cron library: the daemon decides due-ness with this same parser,
/// and a preview that disagrees with the scheduler (on six-field padding, or
/// day-of-week numbering) is worse than no preview at all.
///
/// `Err` means the expression does not parse. `Ok(vec![])` means it parses but
/// will never fire again — two different problems, and the caller shows two
/// different messages.
#[tauri::command]
pub fn cron_preview(expr: String, count: usize) -> Result<Vec<String>, String> {
    let fires = mur_agent_runtime::scheduler::next_n_fires(expr.trim(), count)
        .map_err(|e| e.to_string())?;
    Ok(fires
        .iter()
        .map(|t| t.format("%-m/%-d %H:%M").to_string())
        .collect())
}

#[tauri::command]
pub fn get_fleet_autorun() -> Result<bool, String> {
    let cfg = mur_core::store::config::load_config().map_err(|e| e.to_string())?;
    Ok(cfg.fleet.autorun)
}

#[tauri::command]
pub fn set_fleet_autorun(enabled: bool) -> Result<(), String> {
    let mut cfg = mur_core::store::config::load_config().map_err(|e| e.to_string())?;
    cfg.fleet.autorun = enabled;
    mur_core::store::config::save_config(&cfg).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn fleet_send(name: String, text: String) -> Result<String, String> {
    let home = mur_home_path();
    let job = jobs::enqueue_job(&home, &name, &text, "hub").map_err(|e| e.to_string())?;
    Ok(job.id)
}

/// What a Hub cancel came to. `StateChanged` means the job started running
/// after the operator confirmed it as queued: nothing was written, and the UI
/// asks again under the running-job warning before retrying.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CancelOutcome {
    Reported { message: String },
    StateChanged { now: JobStatus },
}

/// Cancel a queued or running job the operator confirmed as `seen`. The same
/// core entry murmur uses, so the Hub adds no admission rules of its own; the
/// core refuses a job that began running since the confirm. A running job
/// waits for the loop to close it (up to the core's bound), so this runs off
/// the async workers.
#[tauri::command]
pub async fn fleet_cancel_job(
    name: String,
    id: String,
    seen: JobStatus,
) -> Result<CancelOutcome, String> {
    let home = mur_home_path();
    tokio::task::spawn_blocking(move || {
        match cancel::cancel_job_as_seen(&home, &name, &id, seen, &mut |_| {}) {
            Ok(report) => Ok(CancelOutcome::Reported {
                message: report.message(&name),
            }),
            Err(e) => match e.downcast_ref::<cancel::StateChanged>() {
                Some(changed) => Ok(CancelOutcome::StateChanged { now: changed.now }),
                None => Err(e.to_string()),
            },
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn fleet_jobs(name: String, all: bool) -> Result<Vec<JobRow>, String> {
    let home = mur_home_path();
    let job_list = jobs::list_jobs(&home, &name).map_err(|e| e.to_string())?;
    let filtered: Vec<_> = if all {
        job_list
    } else {
        job_list
            .into_iter()
            .filter(|j| !j.status.is_terminal())
            .collect()
    };
    let fleet = store::load_fleet(&home, &name).map_err(|e| e.to_string())?;
    let events = channel_events(&home, &fleet.channel_id);
    Ok(filtered
        .into_iter()
        .map(|job| {
            let mut row = job_to_row(job);
            if let Some(run_id) = row.run_id.as_deref()
                && let Some(stop) = stop_of(&events, run_id)
            {
                row.stop_reason = Some(stop.stop_reason);
                row.remedy = stop.remedy;
            }
            row
        })
        .collect())
}

#[tauri::command]
pub fn fleet_add_member(name: String, agent: String) -> Result<(), String> {
    let home = mur_home_path();
    roster::cmd_fleet_add(&home, &name, vec![agent]).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn fleet_remove_member(name: String, agent: String) -> Result<(), String> {
    let home = mur_home_path();
    roster::cmd_fleet_remove(&home, &name, vec![agent]).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn fleet_export_to(name: String, path: String) -> Result<(), String> {
    let home = mur_home_path();
    let out_path = PathBuf::from(&path);
    let now = chrono::Utc::now().to_rfc3339();
    export::cmd_fleet_export(&home, &name, false, Some(out_path), &now).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn fleet_export(name: String) -> Result<String, String> {
    let home = mur_home_path();
    let out_path = if let Some(desktop) = dirs::desktop_dir().filter(|d| d.exists()) {
        desktop.join(format!("{name}.fleet"))
    } else {
        let fallback = home.join("exports");
        std::fs::create_dir_all(&fallback).map_err(|e| e.to_string())?;
        fallback.join(format!("{name}.fleet"))
    };
    let now = chrono::Utc::now().to_rfc3339();
    export::cmd_fleet_export(&home, &name, false, Some(out_path.clone()), &now)
        .map_err(|e| e.to_string())?;
    Ok(out_path.to_string_lossy().to_string())
}

#[tauri::command]
pub fn fleet_import(path: String) -> Result<String, String> {
    let home = mur_home_path();
    let file = PathBuf::from(&path);
    // Extract fleet name from filename stem: "dev-squad.fleet" → "dev-squad"
    let fleet_name = file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string();
    import::cmd_fleet_import(
        &home,
        &file,
        import::ImportOpts {
            force: false,
            no_members: false,
            yes: true,
        },
    )
    .map_err(|e| e.to_string())?;
    Ok(fleet_name)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use mur_common::fleet::{Job, JobStatus};

    fn make_job(id: &str, status: JobStatus) -> Job {
        Job {
            id: id.to_string(),
            text: "test".to_string(),
            source: "cli".to_string(),
            status,
            created_at: "2024-01-01T00:00:00Z".to_string(),
            started_at: None,
            finished_at: None,
            run_id: None,
            result: None,
            error: None,
            spent_usd: None,
        }
    }

    #[test]
    fn job_to_row_maps_status_to_string() {
        assert_eq!(
            job_to_row(make_job("a", JobStatus::Running)).status,
            "running"
        );
        assert_eq!(job_to_row(make_job("b", JobStatus::Done)).status, "done");
        assert_eq!(
            job_to_row(make_job("c", JobStatus::Failed)).status,
            "failed"
        );
        assert_eq!(
            job_to_row(make_job("d", JobStatus::Queued)).status,
            "queued"
        );
        assert_eq!(
            job_to_row(make_job("e", JobStatus::Canceled)).status,
            "canceled"
        );
    }

    #[test]
    fn display_falls_back_to_name() {
        assert_eq!(display("dev", ""), "dev");
        assert_eq!(display("dev", "Dev Squad"), "Dev Squad");
    }

    #[test]
    fn parallel_summary_view_speculative_and_partition() {
        use mur_common::parallel::{
            JudgeConfig, ParallelConfig, ParallelMode, PartitionConfig, TrackConfig,
        };

        let spec = ParallelConfig {
            mode: ParallelMode::Speculative,
            tracks: vec![
                TrackConfig {
                    name: "a".into(),
                    approach: "x".into(),
                    model: None,
                },
                TrackConfig {
                    name: "b".into(),
                    approach: "y".into(),
                    model: None,
                },
            ],
            judge: JudgeConfig {
                model: "claude-opus-4-8".into(),
                rubric: Default::default(),
            },
            pre_filter: vec![],
            partition: None,
        };
        let view = parallel_summary_view(&spec);
        assert_eq!(view.mode, "speculative");
        assert_eq!(view.track_count, 2);
        assert_eq!(view.target_file, None);

        let part = ParallelConfig {
            mode: ParallelMode::Partition,
            tracks: vec![],
            judge: JudgeConfig {
                model: "claude-opus-4-8".into(),
                rubric: Default::default(),
            },
            pre_filter: vec![],
            partition: Some(PartitionConfig {
                target_file: "src/widget.rs".into(),
            }),
        };
        let view2 = parallel_summary_view(&part);
        assert_eq!(view2.mode, "partition");
        assert_eq!(view2.track_count, 0);
        assert_eq!(view2.target_file.as_deref(), Some("src/widget.rs"));
    }

    #[test]
    fn last_run_reads_sentinel_and_handles_absence() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let fleet_dir = store::fleet_dir(home, "dev");
        std::fs::create_dir_all(&fleet_dir).unwrap();

        assert_eq!(read_last_run_rfc3339(home, "dev"), None);

        std::fs::write(fleet_dir.join(".last_run"), "1751328000").unwrap();
        let got = read_last_run_rfc3339(home, "dev").unwrap();
        // RFC3339-parseable and round-trips to the same unix timestamp (avoids
        // hardcoding a guessed calendar year, which would be a flaky assertion).
        let parsed = chrono::DateTime::parse_from_rfc3339(&got).unwrap();
        assert_eq!(parsed.timestamp(), 1751328000);
    }

    #[test]
    fn stop_of_finds_the_runs_state_change_and_its_children() {
        use mur_common::channel::{ChannelActor, ChannelEvent, EventKind};
        let ev = |run_id: &str, reason: &str| ChannelEvent {
            seq: 1,
            ts: chrono::Utc::now(),
            actor: ChannelActor::System,
            kind: EventKind::StateChange,
            payload: serde_json::json!({"from":"working","to":"failed","stop_reason": reason,"remedy":"raise it","run_id": run_id}),
            idempotency_key: None,
            sig: None,
            key_version: None,
            prev_hash: None,
        };
        let events = vec![ev("fleet-dev-abc", "deadline")];
        assert_eq!(
            stop_of(&events, "fleet-dev-abc").unwrap().stop_reason,
            "deadline"
        );
        assert_eq!(
            stop_of(&events, "fleet-dev-abc-3").unwrap().stop_reason,
            "deadline",
            "an iteration run named under the loop"
        );
        assert!(stop_of(&events, "run-other").is_none());
    }

    #[test]
    fn newest_stop_picks_the_latest_state_change_with_a_reason() {
        use mur_common::channel::{ChannelActor, ChannelEvent, EventKind};
        let ev = |run_id: &str, reason: &str| ChannelEvent {
            seq: 1,
            ts: chrono::Utc::now(),
            actor: ChannelActor::System,
            kind: EventKind::StateChange,
            payload: serde_json::json!({"from":"working","to":"failed","stop_reason": reason,"remedy":null,"run_id": run_id}),
            idempotency_key: None,
            sig: None,
            key_version: None,
            prev_hash: None,
        };
        let events = vec![ev("fleet-dev-1", "stuck"), ev("fleet-dev-2", "budget")];
        assert_eq!(newest_stop(&events).unwrap().stop_reason, "budget");
        assert_eq!(newest_stop(&[]), None);
    }
}
