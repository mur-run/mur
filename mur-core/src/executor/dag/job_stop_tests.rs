//! #3313: `mur job stop` stops the run, it does not only mark its record.
//!
//! The stop is always ordered on something observed (a step recorded as
//! running, a delegation received), never on a sleep.

use super::*;
use crate::run_status::{RunKind, State, store};
use mur_common::skill::manifest::RetryConfig;

const RUN: &str = "run-3313";

/// Longest wait for something the run is expected to do.
const CEILING: Duration = Duration::from_secs(20);

fn sh(id: &str, deps: &[&str], cmd: String) -> ProcedureStep {
    ProcedureStep {
        id: Some(id.into()),
        description: format!("{id} step"),
        command: Some(cmd),
        depends_on: deps.iter().map(|d| d.to_string()).collect(),
        ..Default::default()
    }
}

/// A shell step that ends with `exit` once `gate` exists.
fn held(id: &str, gate: &Path, exit: i32) -> ProcedureStep {
    let gate = gate.display();
    sh(
        id,
        &[],
        format!("while [ ! -e '{gate}' ]; do sleep 0.05; done; exit {exit}"),
    )
}

fn opts(kind: RunKind, channel_id: Option<String>) -> DagExecOptions<'static> {
    DagExecOptions {
        channel_id,
        run_id: RUN.into(),
        run_kind: Some(kind),
        ..DagExecOptions::default()
    }
}

fn record(home: &Path) -> crate::run_status::RunState {
    store::load(home, RUN).unwrap().expect("run recorded")
}

/// What `mur job stop` writes.
fn mark_stopped(home: &Path) {
    assert!(store::update(home, RUN, |r| r.state = State::Stopped).unwrap());
}

/// Wait until the record satisfies `ready`.
async fn recorded(home: &Path, ready: impl Fn(&crate::run_status::RunState) -> bool) {
    let since = std::time::Instant::now();
    while !store::load(home, RUN)
        .ok()
        .flatten()
        .is_some_and(|r| ready(&r))
    {
        assert!(since.elapsed() < CEILING, "the run never got there");
        sleep(Duration::from_millis(20)).await;
    }
}

fn running(id: &'static str) -> impl Fn(&crate::run_status::RunState) -> bool {
    move |r| {
        r.steps
            .iter()
            .any(|s| s.id == id && s.state == State::Running)
    }
}

/// The report itself: stopped while the first step runs, the second step used
/// to run anyway and the record flipped back to `done`.
#[tokio::test]
async fn a_job_stop_starts_no_later_step_and_the_record_stays_stopped() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, gate, marker) = (tmp.path(), tmp.path().join("gate"), tmp.path().join("ran"));
    let proc = Procedure {
        variables: vec![],
        steps: vec![
            held("s0", &gate, 0),
            sh("s1", &["s0"], format!("touch '{}'", marker.display())),
        ],
    };
    let o = opts(RunKind::Workflow, None);
    let (out, ()) = tokio::join!(execute_dag(home, "t", &proc, &o), async {
        recorded(home, running("s0")).await;
        mark_stopped(home);
        std::fs::write(&gate, "").unwrap();
    });
    assert_eq!(out.unwrap().status, PipelineStatus::Stopped);
    assert!(!marker.exists(), "a step started after `mur job stop`");
    assert_eq!(record(home).state, State::Stopped);
}

/// Stopped while the last step runs: nothing is left to halt, but the run
/// must still not read as done.
#[tokio::test]
async fn a_job_stop_during_the_last_step_never_reads_done() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, gate) = (tmp.path(), tmp.path().join("gate"));
    let proc = Procedure {
        variables: vec![],
        steps: vec![held("s0", &gate, 0)],
    };
    let o = opts(RunKind::Workflow, None);
    let (out, ()) = tokio::join!(execute_dag(home, "t", &proc, &o), async {
        recorded(home, running("s0")).await;
        mark_stopped(home);
        std::fs::write(&gate, "").unwrap();
    });
    assert_eq!(out.unwrap().status, PipelineStatus::Stopped);
    assert_eq!(record(home).state, State::Stopped);
}

/// A step that fails after the stop is the stop's doing: `abort` must not
/// turn the run into a failure.
#[tokio::test]
async fn a_step_failing_after_a_job_stop_does_not_fail_the_run() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, gate) = (tmp.path(), tmp.path().join("gate"));
    let proc = Procedure {
        variables: vec![],
        steps: vec![held("s0", &gate, 3)],
    };
    let o = opts(RunKind::Workflow, None);
    let (out, ()) = tokio::join!(execute_dag(home, "t", &proc, &o), async {
        recorded(home, running("s0")).await;
        mark_stopped(home);
        std::fs::write(&gate, "").unwrap();
    });
    assert_eq!(out.unwrap().status, PipelineStatus::Stopped);
    assert_eq!(record(home).state, State::Stopped);
}

/// No retry is started once the run is stopped.
#[tokio::test]
async fn a_job_stop_starts_no_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, tries) = (tmp.path(), tmp.path().join("tries"));
    let mut step = sh(
        "s0",
        &[],
        format!("echo x >> '{}'; exit 3", tries.display()),
    );
    step.on_failure = FailureAction::Retry;
    step.retry = Some(RetryConfig {
        max_retries: 3,
        backoff_secs: Some(1),
    });
    let proc = Procedure {
        variables: vec![],
        steps: vec![step],
    };
    let o = opts(RunKind::Workflow, None);
    let (out, ()) = tokio::join!(execute_dag(home, "t", &proc, &o), async {
        recorded(home, |r| r.steps.iter().any(|s| s.state == State::Failed)).await;
        mark_stopped(home);
    });
    assert_eq!(out.unwrap().status, PipelineStatus::Stopped);
    assert_eq!(record(home).state, State::Stopped);
    let tries = std::fs::read_to_string(&tries).unwrap().lines().count();
    assert_eq!(tries, 1, "a retry started after `mur job stop`");
}

/// Negative control: the run's own record never stops a run nobody stopped.
#[tokio::test]
async fn a_run_nobody_stopped_still_ends_done() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let proc = Procedure {
        variables: vec![],
        steps: vec![
            sh("s0", &[], "true".into()),
            sh("s1", &["s0"], "true".into()),
        ],
    };
    let o = opts(RunKind::Workflow, None);
    let out = execute_dag(home, "t", &proc, &o).await.unwrap();
    assert_eq!(out.status, PipelineStatus::Success);
    assert_eq!(record(home).state, State::Done);
}

/// The stop can land after the outcome was decided, when nothing polls any
/// more. The record keeps it, unless the run failed: a member that refused the
/// cancel may still be running, and that must stay visible.
#[tokio::test]
async fn a_stop_after_the_outcome_was_decided_is_kept_unless_the_run_failed() {
    for (outcome, want) in [
        (RunOutcome::Done, State::Stopped),
        (RunOutcome::Blocked, State::Stopped),
        (RunOutcome::Failed, State::Failed),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let proc = Procedure {
            variables: vec![],
            steps: vec![sh("s0", &[], "true".into())],
        };
        let o = opts(RunKind::Workflow, None);
        execute_dag(home, "t", &proc, &o).await.unwrap();
        mark_stopped(home);
        let dir = store::run_dir(home, RUN);
        run::finalize_run(home, &dir, true, &mut None, outcome, 0).await;
        assert_eq!(record(home).state, want, "{outcome:?}");
    }
}
