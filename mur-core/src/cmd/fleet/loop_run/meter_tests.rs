//! #2082: the loop meter holds `cost_usd` during an iteration, on actual
//! spend, instead of the pre-iteration projection deciding alone.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use mur_common::model::{BillingMode, ModelEntry};

use super::meter::{arm, iteration_halt};
use crate::cmd::fleet::oneshot_budget::{AgentBilling, BUDGET_STOP_REASON, OneShotBudget};
use crate::executor::dag::{HaltReason, StepEvent, StepEventKind, TokenUsage};

/// An uncapped loop meter: `api` bills at the $1/1k fallback.
fn meter() -> Arc<OneShotBudget> {
    let agents = HashMap::from([(
        "api".to_string(),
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
    Arc::new(OneShotBudget::new(
        f64::INFINITY,
        1.0,
        "router".into(),
        agents,
        models,
    ))
}

fn spend(m: &OneShotBudget, tokens: u64) {
    m.record(&StepEvent {
        id: "s".into(),
        agent: Some("api".into()),
        kind: StepEventKind::Done,
        usage: TokenUsage {
            input: tokens,
            output: 0,
            model_ref: None,
            by_model: vec![],
        },
        error: None,
        attempt: Default::default(),
    });
}

#[test]
fn an_armed_meter_halts_mid_iteration_once_actual_spend_reaches_the_cap() {
    let m = meter();
    assert!(!arm(&m, Some(5.0), 0.0, 0.0), "nothing spent yet");
    let home = tempfile::tempdir().unwrap();
    let halt = iteration_halt(home.path(), "dev", "r1", None, false, &m).0;
    spend(&m, 3_000);
    assert!(halt().is_none(), "$3 of $5 keeps running");
    spend(&m, 2_000);
    match halt() {
        Some(HaltReason::Limit(why)) => assert!(why.starts_with(BUDGET_STOP_REASON), "{why}"),
        other => panic!("the cap must halt with its own reason, got {other:?}"),
    }
}

#[test]
fn spend_the_meter_never_saw_counts_toward_the_cap() {
    // A resumed run arrives with $4 already spent; the meter has counted $0.
    let m = meter();
    assert!(!arm(&m, Some(5.0), 4.0, 0.0));
    spend(&m, 1_000);
    assert!(m.tripped(), "$4 carried + $1 metered reaches $5");
    assert!(
        m.stop_reason().contains("$5.00 spent of $5.00"),
        "{}",
        m.stop_reason()
    );
}

#[test]
fn a_cap_already_reached_stops_before_the_iteration() {
    let m = meter();
    assert!(arm(&m, Some(5.0), 6.0, 0.0), "over the cap before planning");
}

#[test]
fn metered_spend_is_not_carried_twice() {
    let m = meter();
    spend(&m, 3_000);
    // The loop's `spent` already includes the $3 the meter counted.
    assert!(!arm(&m, Some(5.0), 3.0, 3.0));
    spend(&m, 1_000);
    assert!(!m.tripped(), "$4 of $5, not $7");
}

#[test]
fn an_uncapped_iteration_never_halts_on_cost() {
    let m = meter();
    assert!(!arm(&m, None, 0.0, 0.0));
    spend(&m, 10_000_000);
    let home = tempfile::tempdir().unwrap();
    assert!(iteration_halt(home.path(), "dev", "r1", None, true, &m).0().is_none());
}

/// Spec precedence is Stop, Cancel, Limit, Pause. This is the signal the loop
/// hands the executor, so a spent budget must end the run on its limit even
/// while a pause for the same run is pending — not park it as resumable.
#[test]
fn the_kill_switch_outranks_the_cap_and_the_cap_outranks_pause() {
    use crate::cmd::fleet::control::{paused_path, stopped_path};
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    std::fs::create_dir_all(crate::cmd::fleet::store::fleet_dir(home, "dev")).unwrap();
    let m = meter();
    arm(&m, Some(1.0), 0.0, 0.0);
    let halt = iteration_halt(home, "dev", "r1", None, true, &m).0;
    std::fs::write(paused_path(home, "dev"), "run_id: r1\nrequested_at: t\n").unwrap();
    assert_eq!(
        halt(),
        Some(HaltReason::Pause),
        "under the cap, the pause fires"
    );
    spend(&m, 5_000);
    match halt() {
        Some(HaltReason::Limit(why)) => assert!(why.starts_with(BUDGET_STOP_REASON), "{why}"),
        other => panic!("a spent cap must outrank a pending pause, got {other:?}"),
    }
    std::fs::write(stopped_path(home, "dev"), "stopped\n").unwrap();
    assert_eq!(
        halt(),
        Some(HaltReason::Stop),
        "the kill-switch outranks the cap"
    );
}

/// A run that cannot pause still halts on its cap, and ignores the pause.
#[test]
fn an_unpausable_iteration_still_halts_on_the_cap() {
    use crate::cmd::fleet::control::paused_path;
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    std::fs::create_dir_all(crate::cmd::fleet::store::fleet_dir(home, "dev")).unwrap();
    let m = meter();
    arm(&m, Some(1.0), 0.0, 0.0);
    let halt = iteration_halt(home, "dev", "r1", None, false, &m).0;
    std::fs::write(paused_path(home, "dev"), "run_id: r1\nrequested_at: t\n").unwrap();
    assert_eq!(halt(), None, "an unpausable run ignores the pause");
    spend(&m, 5_000);
    assert!(matches!(halt(), Some(HaltReason::Limit(_))));
}

/// The signal the loop hands the executor, wired as `guarded.rs` wires it: a
/// claimed job id and the real meter. A cancel pending when the cap trips
/// outranks it, so the job ends `Cancel` (and the latch records it). A cancel
/// that lands only AFTER the cap halted the iteration does not take the halt
/// over: the run still ends on its limit and the request is left for later.
#[test]
fn a_cancel_outranks_a_spent_cap_only_when_it_is_there_first() {
    use crate::cmd::fleet::control::{is_cancel_for, request_cancel};
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    std::fs::create_dir_all(crate::cmd::fleet::store::fleet_dir(home, "dev")).unwrap();

    let m = meter();
    arm(&m, Some(1.0), 0.0, 0.0);
    let (halt, latch) = iteration_halt(home, "dev", "r1", Some("job-1"), true, &m);
    spend(&m, 5_000);
    request_cancel(home, "dev", "job-1").unwrap();
    assert_eq!(
        halt(),
        Some(HaltReason::Cancel),
        "both pending at the deciding poll: cancel outranks the spent cap"
    );
    assert!(latch.is_set(), "the loop reads this latch after the DAG");

    let m = meter();
    arm(&m, Some(1.0), 0.0, 0.0);
    let (halt, latch) = iteration_halt(home, "dev", "r1", Some("job-2"), true, &m);
    spend(&m, 5_000);
    assert!(
        matches!(halt(), Some(HaltReason::Limit(_))),
        "with no cancel pending, the spent cap fires"
    );
    request_cancel(home, "dev", "job-2").unwrap();
    assert!(
        matches!(halt(), Some(HaltReason::Limit(_))),
        "a cancel after the cap decided does not relabel the halt"
    );
    assert!(!latch.is_set());
    assert!(is_cancel_for(home, "dev", "job-2"));
}

/// #2082 as filed: a metered fleet whose iteration-1 PROJECTION exceeds its
/// cap ran zero iterations and stopped `Budget` without spending a cent. The
/// projection now only warns; the loop starts, and here drains its (empty)
/// queue. `pm` has no profile, so it bills at the fallback rate — a 3.5M-token
/// projection far above the $0.01 cap.
#[tokio::test]
async fn a_projection_over_the_cap_no_longer_blocks_iteration_one() {
    use super::{LoopStop, run_guarded};
    use mur_common::fleet::{Fleet, FleetLoop};

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let f = Fleet {
        name: "dev".into(),
        display_name: String::new(),
        goal: "g".into(),
        router: None,
        team_id: None,
        members: vec!["pm".into()],
        channel_id: "fleet-dev".into(),
        procedure: vec![],
        rules: vec![],
        skills: vec![],
        loop_cfg: Some(FleetLoop {
            trigger: "manual".into(),
            max_iterations: 0,
            budget_usd: 0.0,
            deadline: String::new(),
            done_when: "queue-empty".into(),
            min_synthesis_chars: None,
            max_unsourced_reports: None,
        }),
        parallel: None,
        hitl: None,
        requires_programs: vec![],
        limits: None,
        needs: vec![],
    };
    crate::cmd::fleet::store::save_fleet(home, &f).unwrap();
    mur_channel::ChannelService::open(home)
        .unwrap()
        .create_for_fleet(
            "dev",
            "mur",
            &["pm".into()],
            mur_channel::service::ChannelOwner::Legacy,
        )
        .unwrap();
    let (stop, iterations, spent) =
        run_guarded(home, "dev", None, None, Some(0.01), None, None, None)
            .await
            .unwrap();
    assert_eq!(
        stop,
        LoopStop::QueueDrained,
        "the projection must not stop the run before it spends anything"
    );
    assert_eq!((iterations, spent), (0, 0.0));
}
