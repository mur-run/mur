//! The run's display-only progress record: how it starts, each iteration's
//! planned steps, and the step observer the fleet loop hands the DAG executor.
//! The observer mutates the shared record and prints one log line per step
//! event. Best-effort throughout: the closure never panics (poison-safe lock)
//! and never affects execution. Split out of `guarded.rs` to keep that file
//! under the 800-line limit.

use super::super::oneshot_budget::OneShotBudget;
use super::*;
use crate::executor::dag::{StepEvent, StepEventKind};

pub(super) fn step_observer(
    progress: Arc<Mutex<RunProgress>>,
    step_home: std::path::PathBuf,
    step_fleet: String,
    meter: Arc<OneShotBudget>,
) -> Arc<dyn Fn(StepEvent) + Send + Sync> {
    let step_progress = progress;
    Arc::new(move |e: StepEvent| {
        // Priced before the display lookup, so a step the progress record
        // does not list is still billed.
        let cost = meter.record(&e);
        let mut g = step_progress.lock().unwrap_or_else(|x| x.into_inner());
        let Some(sp) = g.steps.iter_mut().find(|s| s.id == e.id) else {
            return;
        };
        let now = chrono::Utc::now().to_rfc3339();
        match e.kind {
            StepEventKind::Started => {
                sp.state = StepState::Running;
                sp.started_at = Some(now);
            }
            StepEventKind::Blocked => {
                // Waiting on a human. Not Running (nothing is executing)
                // and not Failed (nothing went wrong): park it back at
                // Pending, which is what it is — work still to do — and
                // say so on its own line so the rail is not silent about
                // why the fleet stopped short.
                sp.state = StepState::Pending;
                println!("⏸ {} awaiting approval", sp.id);
            }
            // Halted by the kill-switch: back to Pending (work not done,
            // nothing failed), with its own line like a blocked step. The
            // halt reason travels in `error`, so a pause is not printed as a
            // stop.
            StepEventKind::Stopped => {
                sp.state = StepState::Pending;
                sp.ended_at = Some(now);
                let (icon, word) = match e.error.as_deref() {
                    Some(crate::executor::dag::PAUSED_REASON) => ("⏸", "paused"),
                    Some(crate::executor::dag::CANCELED_REASON) => ("⏹", "canceled"),
                    _ => ("⏹", "stopped"),
                };
                println!("{icon} {} {word}", sp.id);
            }
            // Skipped only arises without a channel and a fleet run always
            // has one; should it ever arrive, it did not fail.
            StepEventKind::Done | StepEventKind::Failed | StepEventKind::Skipped => {
                let done = e.kind != StepEventKind::Failed;
                sp.state = if done {
                    StepState::Done
                } else {
                    StepState::Failed
                };
                if !e.usage.is_zero() {
                    sp.cost_usd = Some(cost);
                }
                // `✓ s2 research dr_worker_2 $0.08 42s`
                let mark = if done { '✓' } else { '✗' };
                let phase = sp.phase.label();
                let worker = sp.worker.clone().unwrap_or_default();
                let cost = sp.cost_usd.map(|c| format!(" ${c:.2}")).unwrap_or_default();
                let elapsed = sp
                    .started_at
                    .as_deref()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .and_then(|st| {
                        chrono::DateTime::parse_from_rfc3339(&now)
                            .ok()
                            .map(|en| (en - st).num_seconds())
                    })
                    .filter(|s| *s >= 0)
                    .map(|s| format!(" {s}s"))
                    .unwrap_or_default();
                sp.ended_at = Some(now);
                println!("  {mark} {} {phase} {worker}{cost}{elapsed}", e.id);
            }
        }
        g.save(&step_home, &step_fleet);
    })
}

/// The progress record a run starts with (deep-research UX): one best-effort
/// JSON the run output + `mur deep-research` panel render from. Every write is
/// best-effort — a failure must never fail, slow, or change the loop (see
/// `RunProgress::save`).
pub(super) fn run_progress(
    mur_home: &Path,
    fleet: &Fleet,
    run_id: &str,
    iteration: u32,
    budget_usd: Option<f64>,
    spend_usd: f64,
    billable: bool,
) -> RunProgress {
    RunProgress {
        schema_version: 1,
        run_id: run_id.to_string(),
        question: fleet.goal.clone(),
        started_at: chrono::Utc::now().to_rfc3339(),
        finished_at: None,
        outcome: None,
        iteration,
        model: fleet
            .members
            .first()
            .and_then(|m| mur_common::agent::AgentProfile::load(mur_home, m).ok())
            .and_then(|p| p.model_ref),
        budget_usd,
        spend_usd,
        billable: Some(billable),
        steps: vec![],
        artifact_path: None,
        error: None,
        paused_at: None,
    }
}

/// Record an iteration's planned steps as Pending (makes "N pending" real),
/// replacing the prior iteration's so counts reflect the run now.
pub(super) fn record_planned_steps(
    progress: &Mutex<RunProgress>,
    mur_home: &Path,
    name: &str,
    iteration: u32,
    steps: &[mur_common::skill::manifest::ProcedureStep],
) {
    let mut g = lock_progress(progress);
    g.iteration = iteration;
    g.steps = steps
        .iter()
        .enumerate()
        .map(|(i, s)| StepProgress {
            id: s.id.clone().unwrap_or_else(|| i.to_string()),
            worker: s.delegate_to.clone(),
            phase: classify_phase(&s.description),
            desc: s.description.chars().take(120).collect(),
            state: StepState::Pending,
            cost_usd: None,
            started_at: None,
            ended_at: None,
        })
        .collect();
    g.save(mur_home, name);
}
