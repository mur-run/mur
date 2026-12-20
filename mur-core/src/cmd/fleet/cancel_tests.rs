//! One-shot cancel (running-job cancel design §6): the halt the one-shot run
//! hands the DAG, and the job text it reports.

use super::*;
use crate::cmd::fleet::control;
use crate::cmd::fleet::jobs::{enqueue_job, next_queued, save_job};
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
        attempt: Default::default(),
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
        0.0,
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
    let err = end_planning(tmp.path(), "dev", halt, &latch, Some(job.clone()), 0.0).unwrap_err();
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
        0.0,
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
fn cancel_resolves_queued_or_running_on_an_unambiguous_prefix() {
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
        spent_usd: None,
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
    // running resolves too: the run, not this lookup, decides
    assert_eq!(
        resolve_cancelable(&jobs, "abcd").unwrap().id,
        "abcd1234-cccc"
    );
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

#[test]
fn a_terminal_job_is_not_cancelable() {
    let home = home_with_dev();
    let mut job = enqueue_in(&home, "x");
    for status in [JobStatus::Done, JobStatus::Failed, JobStatus::Canceled] {
        job.status = status;
        let err = resolve_cancelable(std::slice::from_ref(&job), &job.id).unwrap_err();
        assert!(format!("{err}").contains("only queued or running"), "{err}");
    }
}

// ── running-job cancel (design §7) ──

fn home_with_dev() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    crate::cmd::fleet::roster::touch_agents_for_test(tmp.path(), &["pm", "mur"]);
    crate::cmd::fleet::create::cmd_fleet_create(
        tmp.path(),
        "dev",
        vec!["pm".into()],
        None,
        None,
        None,
    )
    .unwrap();
    tmp
}

fn enqueue_in(home: &tempfile::TempDir, text: &str) -> Job {
    enqueue_job(home.path(), "dev", text, "cli").unwrap()
}

fn running_in(home: &tempfile::TempDir) -> Job {
    let mut job = enqueue_in(home, "work");
    job.status = JobStatus::Running;
    job.started_at = Some(chrono::Utc::now().to_rfc3339());
    save_job(home.path(), "dev", &job).unwrap();
    job
}

fn status_of(home: &Path, id: &str) -> JobStatus {
    crate::cmd::fleet::jobs::list_jobs_raw(home, "dev")
        .unwrap()
        .into_iter()
        .find(|j| j.id == id)
        .unwrap()
        .status
}

/// Play the loop: once the request is on disk, close the job as `to`.
fn close_when_requested(home: &Path, job: &Job, to: JobStatus) -> std::thread::JoinHandle<()> {
    let (home, mut job) = (home.to_path_buf(), job.clone());
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !control::is_cancel_for(&home, "dev", &job.id) {
            assert!(
                std::time::Instant::now() < deadline,
                "no cancel request written"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        job.status = to;
        save_job(&home, "dev", &job).unwrap();
    })
}

#[test]
fn cancel_job_dequeues_a_queued_job_without_a_run() {
    let home = home_with_dev();
    let job = enqueue_in(&home, "later");
    let report = cancel_job(home.path(), "dev", &job.id, &mut |_| {}).unwrap();
    assert_eq!(report, CancelReport::Dequeued { id: job.id.clone() });
    assert_eq!(status_of(home.path(), &job.id), JobStatus::Canceled);
    assert!(!control::is_cancel_for(home.path(), "dev", &job.id));
}

#[test]
fn a_running_job_the_loop_closes_reports_canceled() {
    let home = home_with_dev();
    let job = running_in(&home);
    let _lock = crate::cmd::fleet::loop_run::run_lock::acquire(home.path(), "dev").unwrap();
    let loop_ = close_when_requested(home.path(), &job, JobStatus::Canceled);
    let mut lines = Vec::new();
    let report = cancel_job(home.path(), "dev", &job.id, &mut |l| {
        lines.push(l.to_string())
    })
    .unwrap();
    loop_.join().unwrap();
    assert_eq!(report, CancelReport::Canceled { id: job.id.clone() });
    assert_eq!(lines.len(), 1, "one interim line: {lines:?}");
    assert!(report.message("dev").contains("moves on"));
}

#[test]
fn a_job_that_finishes_first_is_reported_and_its_request_removed() {
    let home = home_with_dev();
    let job = running_in(&home);
    let _lock = crate::cmd::fleet::loop_run::run_lock::acquire(home.path(), "dev").unwrap();
    let loop_ = close_when_requested(home.path(), &job, JobStatus::Done);
    let report = cancel_job(home.path(), "dev", &job.id, &mut |_| {}).unwrap();
    loop_.join().unwrap();
    assert!(
        matches!(
            &report,
            CancelReport::FinishedFirst {
                status: JobStatus::Done,
                ..
            }
        ),
        "{report:?}"
    );
    assert!(
        !control::is_cancel_for(home.path(), "dev", &job.id),
        "finished first must remove the request"
    );
}

#[test]
fn a_job_still_running_when_the_wait_ends_keeps_its_request() {
    let home = home_with_dev();
    let job = running_in(&home);
    let _lock = crate::cmd::fleet::loop_run::run_lock::acquire(home.path(), "dev").unwrap();
    let report = cancel_resolved(
        home.path(),
        "dev",
        job.clone(),
        None,
        &mut |_| {},
        std::time::Duration::ZERO,
    )
    .unwrap();
    assert_eq!(report, CancelReport::StillRunning { id: job.id.clone() });
    assert!(
        control::is_cancel_for(home.path(), "dev", &job.id),
        "the run must still find the request"
    );
    assert!(report.message("dev").contains("mur fleet jobs dev"));
}

/// The CLI resolves before its y/N prompt; a run that claims the job while the
/// prompt is open must not have its claim overwritten by the stale copy.
#[test]
fn a_job_claimed_during_the_prompt_is_canceled_as_running_not_dequeued() {
    let home = home_with_dev();
    let stale = enqueue_in(&home, "claimed mid-prompt");
    let mut claimed = stale.clone();
    claimed.status = JobStatus::Running;
    claimed.started_at = Some(chrono::Utc::now().to_rfc3339());
    save_job(home.path(), "dev", &claimed).unwrap();
    let _lock = crate::cmd::fleet::loop_run::run_lock::acquire(home.path(), "dev").unwrap();
    let loop_ = close_when_requested(home.path(), &claimed, JobStatus::Canceled);
    let mut lines = Vec::new();
    let report = cancel_resolved(
        home.path(),
        "dev",
        stale.clone(),
        None,
        &mut |l| lines.push(l.to_string()),
        std::time::Duration::from_secs(10),
    )
    .unwrap();
    loop_.join().unwrap();
    assert_eq!(
        report,
        CancelReport::Canceled {
            id: stale.id.clone()
        }
    );
    assert_eq!(lines.len(), 1, "took the running path: {lines:?}");
}

#[test]
fn a_job_that_finished_during_the_prompt_is_reported_not_overwritten() {
    let home = home_with_dev();
    let stale = enqueue_in(&home, "done mid-prompt");
    let mut done = stale.clone();
    done.status = JobStatus::Done;
    save_job(home.path(), "dev", &done).unwrap();
    let report = cancel_resolved(
        home.path(),
        "dev",
        stale.clone(),
        None,
        &mut |_| {},
        std::time::Duration::ZERO,
    )
    .unwrap();
    assert!(
        matches!(
            &report,
            CancelReport::FinishedFirst {
                status: JobStatus::Done,
                ..
            }
        ),
        "{report:?}"
    );
    assert_eq!(status_of(home.path(), &stale.id), JobStatus::Done);
}

#[test]
fn a_running_job_with_no_live_run_is_refused_and_writes_nothing() {
    let home = home_with_dev();
    let job = running_in(&home);
    let err = cancel_job(home.path(), "dev", &job.id, &mut |_| {}).unwrap_err();
    assert!(
        format!("{err}").contains("no run of fleet 'dev' is live"),
        "{err}"
    );
    assert!(!control::is_cancel_for(home.path(), "dev", &job.id));
    assert_eq!(status_of(home.path(), &job.id), JobStatus::Running);
}

#[test]
fn running_verdict_refuses_stopped_and_paused_and_allows_a_live_run() {
    let stopped = running_verdict("dev", "j1", true, true, None).unwrap_err();
    assert!(format!("{stopped}").contains("is stopped"), "{stopped}");
    let paused = running_verdict("dev", "j1", false, false, Some("j1")).unwrap_err();
    assert!(
        format!("{paused}").contains("mur fleet resume dev"),
        "{paused}"
    );
    let orphan = running_verdict("dev", "j1", false, false, Some("other")).unwrap_err();
    assert!(
        format!("{orphan}").contains("mur fleet jobs dev"),
        "{orphan}"
    );
    running_verdict("dev", "j1", false, true, None).unwrap();
}

/// #2864: a run halted during planning returns before any run record or
/// meter exists, so the planning turn's spend must still land on the job.
#[test]
fn a_planning_halt_records_the_router_spend_on_the_job() {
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
        0.25,
    )
    .unwrap();
    assert_eq!(saved(tmp.path(), &job.id).spent_usd, Some(0.25));
}

/// A run that spent nothing leaves the job file without a spend field.
#[test]
fn a_free_planning_halt_leaves_the_spend_unset() {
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
        0.0,
    )
    .unwrap();
    assert_eq!(saved(tmp.path(), &job.id).spent_usd, None);
}

/// #2864 re-review: the halt path prices the router turn with the fleet's own
/// registry rates before it ends planning — a caller passing `0.0` (or an
/// unpriced figure) would leave the job's spend unset or wrong.
#[test]
fn a_planning_halt_prices_the_router_turn_at_the_fleets_rates() {
    use super::super::oneshot_budget::tests::write_agent;
    use super::super::plan::PlanHalt;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    std::fs::write(
        home.join("models.yaml"),
        "schema_version: 1\nmodels:\n  \
         api:\n    provider: openai\n    model: gpt-x\n    billing: usage_billed\n    \
         input_cost_per_1k: 0.1\n    output_cost_per_1k: 0.5\n",
    )
    .unwrap();
    write_agent(home, "router", "api", &[]);
    write_agent(home, "worker", "api", &[]);
    let fleet: mur_common::fleet::Fleet = serde_yaml_ng::from_str(
        "name: dev\ngoal: g\nrouter: router\nmembers: [worker]\nchannel_id: fleet-dev\n",
    )
    .unwrap();
    let job = claimed_job(home);
    let latch = cancelled_planning(home, &job);
    let usage = TokenUsage {
        input: 2_000,
        output: 1_000,
        model_ref: Some("gpt-x".into()),
        by_model: vec![],
    };
    end_planning_turn(
        home,
        "dev",
        &fleet,
        PlanHalt::Stopped,
        &latch,
        Some(job.clone()),
        &usage,
    )
    .unwrap();
    // 2k in at $0.1/1k + 1k out at $0.5/1k.
    let spent = saved(home, &job.id)
        .spent_usd
        .expect("the router turn was priced");
    assert!((spent - 0.7).abs() < 1e-9, "{spent}");
}

/// The Hub confirmed a queued job, but it started running before the click
/// landed: refuse with `StateChanged` and leave no request behind, so the
/// operator is asked again under the running-job warning.
#[test]
fn a_job_that_started_after_a_queued_confirm_is_refused() {
    let home = home_with_dev();
    let job = running_in(&home);
    let _lock = crate::cmd::fleet::loop_run::run_lock::acquire(home.path(), "dev").unwrap();
    let err = cancel_resolved(
        home.path(),
        "dev",
        job.clone(),
        Some(JobStatus::Queued),
        &mut |_| {},
        std::time::Duration::ZERO,
    )
    .unwrap_err();
    let changed = err.downcast_ref::<StateChanged>().expect("a StateChanged");
    assert_eq!(changed.seen, JobStatus::Queued);
    assert_eq!(changed.now, JobStatus::Running);
    assert!(
        !control::is_cancel_for(home.path(), "dev", &job.id),
        "a refused cancel must not leave a request"
    );
}

/// Confirmed as running and still running: the cancel goes through.
#[test]
fn a_job_confirmed_as_running_is_still_canceled() {
    let home = home_with_dev();
    let job = running_in(&home);
    let _lock = crate::cmd::fleet::loop_run::run_lock::acquire(home.path(), "dev").unwrap();
    let report = cancel_resolved(
        home.path(),
        "dev",
        job.clone(),
        Some(JobStatus::Running),
        &mut |_| {},
        std::time::Duration::ZERO,
    )
    .unwrap();
    assert_eq!(report, CancelReport::StillRunning { id: job.id.clone() });
}

/// A queued confirm on a job still queued dequeues it as before.
#[test]
fn a_queued_confirm_on_a_queued_job_dequeues() {
    let home = home_with_dev();
    let job = enqueue_in(&home, "x");
    let report = cancel_resolved(
        home.path(),
        "dev",
        job.clone(),
        Some(JobStatus::Queued),
        &mut |_| {},
        std::time::Duration::ZERO,
    )
    .unwrap();
    assert_eq!(report, CancelReport::Dequeued { id: job.id });
}
