//! One-shot cancel (running-job cancel design §6): the halt the one-shot run
//! hands the DAG, and the job text it reports.

use super::*;
use crate::cmd::fleet::control;
use crate::cmd::fleet::oneshot_budget::{AgentBilling, BUDGET_STOP_REASON, OneShotBudget};
use crate::executor::dag::{HaltReason, StepEvent, StepEventKind, TokenUsage};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

/// A $1 cap; `api` bills at the $1/1k fallback (its model is unregistered).
fn budget() -> Arc<OneShotBudget> {
    let agents = HashMap::from([(
        "api".to_string(),
        AgentBilling {
            bills: true,
            model_ref: None,
        },
    )]);
    Arc::new(
        OneShotBudget::new(1.0, 1.0, "router".into(), agents, BTreeMap::new()).with_warnings(false),
    )
}

/// Spend $2 against the $1 cap.
fn trip(b: &OneShotBudget) {
    b.record(&StepEvent {
        id: "s".into(),
        agent: Some("api".into()),
        kind: StepEventKind::Done,
        usage: TokenUsage {
            input: 2_000,
            output: 0,
            model_ref: None,
            by_model: vec![],
        },
        error: None,
    });
    assert!(b.tripped());
}

/// The halt `mur fleet run` builds for `job_id`, with the cap `b`.
fn one_shot(
    home: &Path,
    job_id: Option<&str>,
    b: &Arc<OneShotBudget>,
) -> (crate::executor::dag::HaltSignal, control::CancelLatch) {
    one_shot_halt(home, "dev", "run-1", job_id, Some(b))
}

#[test]
fn the_text_names_cancel_then_the_cap_then_the_kill_switch() {
    let b = budget();
    assert_eq!(stop_text(None, false), "stopped by `mur fleet stop`");
    assert_eq!(stop_text(Some(&b), false), "stopped by `mur fleet stop`");
    assert_eq!(stop_text(None, true), CANCEL_JOB_ERROR);
    trip(&b);
    assert!(stop_text(Some(&b), false).starts_with(BUDGET_STOP_REASON));
    assert_eq!(
        stop_text(Some(&b), true),
        CANCEL_JOB_ERROR,
        "a cancel that decided the halt is reported as the cancel"
    );
}

#[test]
fn a_cancel_for_the_runs_job_halts_and_latches() {
    let tmp = tempfile::tempdir().unwrap();
    let b = budget();
    let (sig, latch) = one_shot(tmp.path(), Some("job-1"), &b);
    assert_eq!(sig(), None);
    control::request_cancel(tmp.path(), "dev", "job-other").unwrap();
    assert_eq!(sig(), None, "another job's cancel is not this run's");
    control::request_cancel(tmp.path(), "dev", "job-1").unwrap();
    assert_eq!(sig(), Some(HaltReason::Cancel));
    assert!(latch.is_set());
    control::clear_cancel(tmp.path(), "dev", "job-1").unwrap();
    assert_eq!(
        sig(),
        Some(HaltReason::Cancel),
        "the latch outlives the file"
    );
}

#[test]
fn the_wrapped_cap_still_halts_and_keeps_its_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let b = budget();
    let (sig, latch) = one_shot(tmp.path(), Some("job-1"), &b);
    trip(&b);
    assert_eq!(sig(), Some(HaltReason::Limit(b.stop_reason())));
    // A cancel arriving after the cap decided the halt does not relabel it.
    control::request_cancel(tmp.path(), "dev", "job-1").unwrap();
    assert!(matches!(sig(), Some(HaltReason::Limit(_))));
    assert!(!latch.is_set());
}

#[test]
fn cancel_and_cap_pending_at_the_same_poll_report_cancel() {
    let tmp = tempfile::tempdir().unwrap();
    let b = budget();
    let (sig, latch) = one_shot(tmp.path(), Some("job-1"), &b);
    trip(&b);
    control::request_cancel(tmp.path(), "dev", "job-1").unwrap();
    assert_eq!(sig(), Some(HaltReason::Cancel));
    assert!(latch.is_set());
    assert_eq!(stop_text(Some(&b), latch.is_set()), CANCEL_JOB_ERROR);
}

#[test]
fn a_run_without_a_job_can_never_be_cancelled() {
    let tmp = tempfile::tempdir().unwrap();
    let b = budget();
    let (sig, latch) = one_shot(tmp.path(), None, &b);
    control::request_cancel(tmp.path(), "dev", "job-1").unwrap();
    assert_eq!(sig(), None);
    assert!(!latch.is_set());
    trip(&b);
    assert!(
        matches!(sig(), Some(HaltReason::Limit(_))),
        "the cap still binds"
    );
}

#[test]
fn the_kill_switch_outranks_a_cancel() {
    let tmp = tempfile::tempdir().unwrap();
    let b = budget();
    let (sig, _) = one_shot(tmp.path(), Some("job-1"), &b);
    let stopped = control::stopped_path(tmp.path(), "dev");
    std::fs::create_dir_all(stopped.parent().unwrap()).unwrap();
    std::fs::write(&stopped, "stopped\n").unwrap();
    control::request_cancel(tmp.path(), "dev", "job-1").unwrap();
    assert_eq!(sig(), Some(HaltReason::Stop));
}
