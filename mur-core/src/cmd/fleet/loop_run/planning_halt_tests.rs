//! `settle_planning_halt` on a run that already has history (PR #2823 sixth
//! review): a previous iteration's plan in the progress file and spend on the
//! meter, so "the stale plan is cleared" and "this iteration is billed" are
//! observable. The socket tests in `plan_cancel_tests` cancel on the first
//! planning turn, where both would hold with no code at all.

use std::collections::{BTreeMap, HashMap};
use std::ops::ControlFlow;
use std::sync::Mutex;

use mur_common::fleet::{Fleet, Job, JobStatus};
use mur_common::model::{BillingMode, ModelEntry};

use super::cancel::{LoopScope, LoopTally, settle_planning_halt};
use super::*;
use crate::channel_writer::{CONTROL_PLANE_AGENT, plant_identity_for};
use crate::cmd::fleet::control::{self, CancelLatch};
use crate::cmd::fleet::oneshot_budget::{AgentBilling, OneShotBudget};
use crate::cmd::fleet::plan::PlanHalt;
use crate::cmd::fleet::progress::{Phase, StepProgress, StepState};
use crate::cmd::fleet::{jobs, store};
use crate::executor::dag::TokenUsage;

const ROUTER: &str = "orchestrator";
const RUN: &str = "halt-run";
/// What the run had spent (and the meter counted) before this iteration.
const PRIOR: f64 = 0.5;
/// What the halted iteration's turns cost on the meter ($1/1k tokens).
const THIS_ITERATION: f64 = 2.0;
const PRIOR_ITERATIONS: u32 = 1;

struct Fixture {
    tmp: tempfile::TempDir,
    _env: mur_common::test_env::EnvGuard,
    fleet: Fleet,
    svc: mur_channel::ChannelService,
    meter: OneShotBudget,
    progress: Mutex<RunProgress>,
    job: Job,
}

impl Fixture {
    fn home(&self) -> &std::path::Path {
        self.tmp.path()
    }
}

fn tokens(n: u64) -> TokenUsage {
    TokenUsage {
        input: n,
        output: 0,
        model_ref: None,
        by_model: vec![],
    }
}

fn fixture() -> Fixture {
    let mut env = mur_common::test_env::EnvGuard::hold();
    env.unset_var("MUR_CHANNEL_REQUIRE_SIG");
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    plant_identity_for(home, CONTROL_PLANE_AGENT);
    plant_identity_for(home, ROUTER);
    let fleet: Fleet = serde_yaml::from_str(&format!(
        "name: dev\nchannel_id: fleet-dev\nmembers: [m1, m2]\nrouter: {ROUTER}\ngoal: g\n"
    ))
    .unwrap();
    store::save_fleet(home, &fleet).unwrap();
    let svc = mur_channel::ChannelService::open(home).unwrap();
    svc.create_for_fleet(
        "dev",
        ROUTER,
        &["m1".into(), "m2".into()],
        mur_channel::service::ChannelOwner::Legacy,
    )
    .unwrap();
    let agents = HashMap::from([(
        ROUTER.to_string(),
        AgentBilling {
            bills: true,
            model_ref: Some("unpriced".into()),
        },
    )]);
    let models = BTreeMap::from([(
        "unpriced".to_string(),
        ModelEntry {
            billing: Some(BillingMode::UsageBilled),
            ..Default::default()
        },
    )]);
    let meter = OneShotBudget::new(f64::INFINITY, 1.0, ROUTER.into(), agents, models);
    // The previous iteration, already billed into `spent` and `metered`.
    meter.record_router(&tokens(500));
    let mut job = jobs::enqueue_job(home, "dev", "first", "cli").unwrap();
    job.status = JobStatus::Running;
    jobs::save_job(home, "dev", &job).unwrap();
    let progress = Mutex::new(RunProgress {
        schema_version: 1,
        run_id: RUN.into(),
        question: "g".into(),
        started_at: "2026-01-01T00:00:00Z".into(),
        finished_at: None,
        outcome: None,
        iteration: PRIOR_ITERATIONS,
        model: None,
        budget_usd: None,
        spend_usd: PRIOR,
        billable: None,
        steps: vec![StepProgress {
            id: "stale".into(),
            worker: Some("m1".into()),
            phase: Phase::Other,
            desc: "the previous iteration's step".into(),
            state: StepState::Done,
            cost_usd: Some(PRIOR),
            started_at: None,
            ended_at: None,
        }],
        artifact_path: None,
        error: None,
        paused_at: None,
    });
    progress.lock().unwrap().save(home, "dev");
    Fixture {
        tmp,
        _env: env,
        fleet,
        svc,
        meter,
        progress,
        job,
    }
}

/// A latch a cancel for the claimed job set, as the planning poll would.
fn cancel_latch(f: &Fixture) -> CancelLatch {
    let (poll, latch) = control::planning_signal(f.home(), "dev", Some(&f.job.id));
    control::request_cancel(f.home(), "dev", &f.job.id).unwrap();
    assert!(poll(), "the poll sees the cancel");
    assert!(latch.is_set());
    latch
}

/// Run `settle_planning_halt` with this iteration's turns on the meter.
/// Returns the verdict and the loop's `(iteration, spent)` afterwards.
fn settle(
    f: &mut Fixture,
    halt: PlanHalt,
    latch: &CancelLatch,
) -> (ControlFlow<LoopStop>, u32, f64) {
    f.meter.record_router(&tokens(2_000));
    let (mut iteration, mut spent, mut metered) = (PRIOR_ITERATIONS, PRIOR, PRIOR);
    let (mut last_seq, mut last_progress) = (0u64, super::clock::Stopwatch::fresh());
    let s = LoopScope {
        mur_home: f.tmp.path(),
        fleet: &f.fleet,
        svc: &f.svc,
        run_id: RUN,
        meter: &f.meter,
        progress: &f.progress,
    };
    let mut job = f.job.clone();
    let flow = settle_planning_halt(
        &s,
        halt,
        latch,
        Some(&mut job),
        LoopTally::of(
            (&mut iteration, &mut spent, &mut metered),
            (&mut last_seq, &mut last_progress),
        ),
    )
    .unwrap();
    f.job = job;
    (flow, iteration, spent)
}

fn assert_cleared_and_billed(f: &Fixture, iteration: u32, spent: f64) {
    let want = PRIOR + THIS_ITERATION;
    assert_eq!(
        iteration,
        PRIOR_ITERATIONS + 1,
        "the halted iteration counts"
    );
    assert!((spent - want).abs() < 1e-9, "billed: {spent}");
    let (p, _) = crate::cmd::fleet::progress::load(f.home(), "dev").expect("progress");
    assert_eq!(p.iteration, PRIOR_ITERATIONS + 1);
    assert!(p.steps.is_empty(), "stale plan left: {:?}", p.steps);
    assert!((p.spend_usd - want).abs() < 1e-9, "saved: {}", p.spend_usd);
}

#[test]
fn a_clean_planning_cancel_clears_the_old_plan_and_bills_the_iteration() {
    let mut f = fixture();
    let latch = cancel_latch(&f);
    let (flow, iteration, spent) = settle(&mut f, PlanHalt::Stopped, &latch);
    assert_eq!(flow, ControlFlow::Continue(()));
    assert_cleared_and_billed(&f, iteration, spent);
    assert_eq!(f.job.status, JobStatus::Canceled);
}

#[test]
fn a_refused_planning_cancel_clears_the_old_plan_and_bills_the_iteration() {
    let mut f = fixture();
    let latch = cancel_latch(&f);
    let halt = PlanHalt::CancelRefused(anyhow::anyhow!("refused"));
    let (flow, iteration, spent) = settle(&mut f, halt, &latch);
    assert_eq!(flow, ControlFlow::Break(LoopStop::IterationFailed));
    assert_cleared_and_billed(&f, iteration, spent);
    assert_eq!(f.job.status, JobStatus::Failed);
}

/// A stop during planning is #2502's path and stays as it was: no count, no
/// bill here, and the progress file keeps what it showed.
#[test]
fn a_planning_stop_leaves_the_count_and_the_progress_alone() {
    let mut f = fixture();
    control::cmd_fleet_stop(f.home(), "dev").unwrap();
    let (flow, iteration, spent) = settle(&mut f, PlanHalt::Stopped, &CancelLatch::default());
    assert_eq!(flow, ControlFlow::Break(LoopStop::Stopped));
    assert_eq!(iteration, PRIOR_ITERATIONS);
    assert!((spent - PRIOR).abs() < 1e-9);
    let mem = f.progress.lock().unwrap().clone();
    let (disk, _) = crate::cmd::fleet::progress::load(f.home(), "dev").expect("progress");
    for (what, p) in [("in memory", &mem), ("on disk", &disk)] {
        assert_eq!(p.iteration, PRIOR_ITERATIONS, "{what}: iteration");
        assert!(
            (p.spend_usd - PRIOR).abs() < 1e-9,
            "{what}: spend {}",
            p.spend_usd
        );
        let [step] = p.steps.as_slice() else {
            panic!("{what}: a stop keeps the progress plan: {:?}", p.steps);
        };
        assert_eq!(step.id, "stale", "{what}: the previous iteration's step");
        assert_eq!(step.worker.as_deref(), Some("m1"), "{what}: worker");
        assert_eq!(step.state, StepState::Done, "{what}: state");
        assert_eq!(step.cost_usd, Some(PRIOR), "{what}: step cost");
    }
}
