//! One-shot cancel (running-job cancel design §6): the halt the one-shot run
//! hands the DAG, and the job text it reports.

use super::*;
use crate::cmd::fleet::control;
use crate::cmd::fleet::jobs::{enqueue_job, next_queued};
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

/// A queued job of fleet `dev`, claimed (`Running`) as the one-shot run does.
fn claimed_job(home: &Path) -> mur_common::fleet::Job {
    let mut job = super::super::jobs::enqueue_job(home, "dev", "t", "cli").unwrap();
    job.status = mur_common::fleet::JobStatus::Running;
    super::super::jobs::save_job(home, "dev", &job).unwrap();
    job
}

fn saved(home: &Path, id: &str) -> mur_common::fleet::Job {
    super::super::jobs::list_jobs(home, "dev")
        .unwrap()
        .into_iter()
        .find(|j| j.id == id)
        .unwrap()
}

/// The planning signal, tripped by a cancel naming `job`'s id.
fn cancelled_planning(home: &Path, job: &mur_common::fleet::Job) -> control::CancelLatch {
    let (stop, latch) = control::planning_signal(home, "dev", Some(&job.id));
    control::request_cancel(home, "dev", &job.id).unwrap();
    assert!(stop(), "a cancel naming the job ends planning");
    latch
}

#[test]
fn a_cancel_during_planning_cancels_the_job_and_clears_the_request() {
    use super::super::plan::PlanHalt;
    let tmp = tempfile::tempdir().unwrap();
    let job = claimed_job(tmp.path());
    let latch = cancelled_planning(tmp.path(), &job);
    end_planning(
        tmp.path(),
        "dev",
        PlanHalt::Stopped,
        &latch,
        Some(job.clone()),
    )
    .unwrap();
    let j = saved(tmp.path(), &job.id);
    assert_eq!(j.status, mur_common::fleet::JobStatus::Canceled);
    assert_eq!(j.error.as_deref(), Some(CANCEL_JOB_ERROR));
    assert!(j.finished_at.is_some());
    assert!(
        j.run_id.is_none(),
        "no run id is minted before planning ends"
    );
    assert!(!control::canceled_path(tmp.path(), "dev", &job.id).exists());
}

#[test]
fn a_refused_planning_cancel_fails_the_job_and_the_run() {
    use super::super::plan::PlanHalt;
    let tmp = tempfile::tempdir().unwrap();
    let job = claimed_job(tmp.path());
    let latch = cancelled_planning(tmp.path(), &job);
    let halt = PlanHalt::CancelRefused(anyhow::anyhow!("refused"));
    let err = end_planning(tmp.path(), "dev", halt, &latch, Some(job.clone())).unwrap_err();
    assert!(
        format!("{err:#}").contains(PLANNING_CANCEL_REFUSED),
        "{err:#}"
    );
    let j = saved(tmp.path(), &job.id);
    assert_eq!(j.status, mur_common::fleet::JobStatus::Failed);
    let text = j.error.unwrap();
    assert!(
        text.starts_with(PLANNING_CANCEL_REFUSED) && text.ends_with("refused"),
        "{text}"
    );
}

#[test]
fn a_planning_stop_with_a_cancel_pending_stays_a_stop() {
    use super::super::plan::PlanHalt;
    let tmp = tempfile::tempdir().unwrap();
    let job = claimed_job(tmp.path());
    let latch = cancelled_planning(tmp.path(), &job);
    let stopped = control::stopped_path(tmp.path(), "dev");
    std::fs::create_dir_all(stopped.parent().unwrap()).unwrap();
    std::fs::write(&stopped, "stopped\n").unwrap();
    end_planning(
        tmp.path(),
        "dev",
        PlanHalt::Stopped,
        &latch,
        Some(job.clone()),
    )
    .unwrap();
    let j = saved(tmp.path(), &job.id);
    assert_eq!(j.status, mur_common::fleet::JobStatus::Canceled);
    assert_eq!(
        j.error.as_deref(),
        Some(super::super::plan_halt::STOPPED_TEXT),
        "Stop outranks Cancel"
    );
}

#[test]
fn a_latch_that_never_fired_leaves_the_request_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let job = claimed_job(tmp.path());
    let (_, latch) = control::planning_signal(tmp.path(), "dev", Some(&job.id));
    control::request_cancel(tmp.path(), "dev", &job.id).unwrap();
    clear_saved(&latch, tmp.path(), "dev", &job);
    assert!(control::canceled_path(tmp.path(), "dev", &job.id).exists());
}

// ── `mur fleet cancel` on queued jobs (moved from jobs.rs) ──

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
    crate::cmd::fleet::create::cmd_fleet_create(home, "dev", vec!["pm".into()], None, None, None)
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
