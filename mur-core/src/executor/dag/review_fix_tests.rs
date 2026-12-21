//! #2956 review fixes: a `--rerun` never retries a step it did not name, a
//! retry keeps its dispatch's generation, `Started` reports the attempt, and
//! a run with no `run_id` resumes past a step it re-ran.
//!
//! Unix-only: the steps are POSIX shell.

use super::*;
use crate::run_status::{RunKind, StepAttempt};
use mur_common::skill::manifest::{FailureAction, RetryConfig};
use std::sync::Mutex;

fn channel(home: &Path, wf: &str) -> (mur_channel::ChannelService, String) {
    crate::channel_writer::plant_writer_identity(home);
    let svc = mur_channel::ChannelService::open(home).unwrap();
    let ch = svc
        .create_for_workflow(wf, mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    (svc, ch.id)
}

fn retried(id: &str, command: String, deps: &[&str]) -> ProcedureStep {
    ProcedureStep {
        id: Some(id.to_string()),
        description: format!("{id} step"),
        command: Some(command),
        depends_on: deps.iter().map(|d| d.to_string()).collect(),
        on_failure: FailureAction::Retry,
        retry: Some(RetryConfig {
            max_retries: 2,
            backoff_secs: None,
        }),
        ..Default::default()
    }
}

fn lines(p: &Path) -> usize {
    std::fs::read_to_string(p).map_or(0, |s| s.lines().count())
}

fn rerun_of(ids: &[&str]) -> std::collections::HashSet<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

/// B1: a step `--rerun` did not name, with no success to hand on and
/// `on_failure: retry`, is refused on its first try AND on every retry.
#[tokio::test]
async fn a_rerun_never_retries_a_step_it_did_not_name() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (_svc, cid) = channel(tmp.path(), "b1-wf");
    let runs = tmp.path().join("s0-runs");
    let procedure = Procedure {
        variables: vec![],
        steps: vec![
            // Fails every time it runs, and counts each run.
            retried("s0", format!("echo x >> '{}'; exit 1", runs.display()), &[]),
            retried("s1", "echo s1".to_string(), &[]),
        ],
    };
    let mut opts = DagExecOptions {
        channel_id: Some(cid),
        run_id: "run-b1".into(),
        yes: true,
        ..Default::default()
    };
    let _ = execute_dag(tmp.path(), "b1-wf", &procedure, &opts).await;
    let original = lines(&runs);
    assert_eq!(original, 3, "first run: s0 tried once and retried twice");

    opts.rerun = rerun_of(&["s1"]);
    let _ = execute_dag(tmp.path(), "b1-wf", &procedure, &opts).await;
    assert_eq!(
        lines(&runs),
        original,
        "--rerun s1 must not dispatch s0, not even as a retry"
    );
}

/// S2: a retry runs under the generation its dispatch settled, even when
/// the failed attempt's `ToolResult` never reached the log.
#[tokio::test]
async fn a_retry_keeps_its_dispatchs_generation_when_the_failure_was_not_logged() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (svc, cid) = channel(tmp.path(), "s2-wf");
    let tried = tmp.path().join("tried");
    let events = tmp.path().join("channels").join(&cid);
    // The first try of the rerun makes the channel's log unwritable before
    // failing, so its `ToolResult` is lost; the retry restores it and passes.
    let procedure = Procedure {
        variables: vec![],
        steps: vec![retried(
            "s0",
            format!(
                "if [ -e '{t}' ]; then chmod -R u+w '{e}'; echo ok; \
                 else touch '{t}'; chmod -R a-w '{e}'; exit 1; fi",
                t = tried.display(),
                e = events.display()
            ),
            &[],
        )],
    };
    let run_id = "run-s2";
    // The original dispatch, recorded as a plain success under generation 0.
    crate::channel_writer::append_as_writer(
        &svc,
        tmp.path(),
        &cid,
        crate::channel_writer::Authorship::system(),
        mur_common::channel::EventKind::ToolResult,
        serde_json::json!({
            "step_id": "s0", "exit_code": 0, "success": true,
            "output": "first", "truncated": false, "run_id": run_id,
        }),
        Some(idem_key(&cid, run_id, "s0", "result")),
    )
    .unwrap();
    if !events.is_dir() {
        eprintln!("skipping: channel log not at {}", events.display());
        return;
    }
    let opts = DagExecOptions {
        channel_id: Some(cid.clone()),
        run_id: run_id.into(),
        rerun: rerun_of(&["s0"]),
        yes: true,
        ..Default::default()
    };
    let _ = execute_dag(tmp.path(), "s2-wf", &procedure, &opts).await;
    let _ = std::process::Command::new("chmod")
        .args(["-R", "u+w"])
        .arg(&events)
        .status();
    let generations: Vec<(bool, u64)> = svc
        .load_events(&cid)
        .unwrap()
        .iter()
        .filter(|e| e.kind == mur_common::channel::EventKind::ToolResult)
        .map(|e| {
            (
                e.payload["success"].as_bool() == Some(true),
                e.payload["rerun"].as_u64().unwrap_or(0),
            )
        })
        .collect();
    assert_eq!(
        generations,
        vec![(true, 0), (true, 1)],
        "the retry's success is generation 1, not a collision with generation 0"
    );
}

/// S1: `Started` already carries the attempt, so status reads right while
/// the step runs, not only once it ends.
#[tokio::test]
async fn started_reports_the_rerun_generation() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (_svc, cid) = channel(tmp.path(), "s1-wf");
    let procedure = Procedure {
        variables: vec![],
        steps: vec![retried("s0", "echo ok".to_string(), &[])],
    };
    let seen: Arc<Mutex<Vec<(StepEventKind, StepAttempt)>>> = Arc::default();
    let sink = seen.clone();
    let mut opts = DagExecOptions {
        channel_id: Some(cid),
        run_id: "run-s1".into(),
        run_kind: Some(RunKind::Job),
        yes: true,
        on_step: Some(Arc::new(move |e: StepEvent| {
            sink.lock().unwrap().push((e.kind, e.attempt));
        })),
        ..Default::default()
    };
    let _ = execute_dag(tmp.path(), "s1-wf", &procedure, &opts).await;
    opts.rerun = rerun_of(&["s0"]);
    seen.lock().unwrap().clear();
    let _ = execute_dag(tmp.path(), "s1-wf", &procedure, &opts).await;
    let started: Vec<StepAttempt> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(k, _)| matches!(k, StepEventKind::Started))
        .map(|(_, a)| *a)
        .collect();
    assert_eq!(started, vec![StepAttempt::new(1, 0, false)]);
}

/// Nit: the caller's observer and the run record's are both fed, each
/// event exactly once — retries included.
#[tokio::test]
async fn each_observer_sees_every_event_once() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (_svc, cid) = channel(tmp.path(), "obs-wf");
    let tried = tmp.path().join("tried");
    let procedure = Procedure {
        variables: vec![],
        steps: vec![retried(
            "s0",
            format!(
                "if [ -e '{t}' ]; then echo ok; else touch '{t}'; exit 1; fi",
                t = tried.display()
            ),
            &[],
        )],
    };
    let seen: Arc<Mutex<Vec<(StepEventKind, u32)>>> = Arc::default();
    let sink = seen.clone();
    let opts = DagExecOptions {
        channel_id: Some(cid),
        run_id: "run-obs".into(),
        run_kind: Some(RunKind::Job),
        yes: true,
        on_step: Some(Arc::new(move |e: StepEvent| {
            sink.lock().unwrap().push((e.kind, e.attempt.retry));
        })),
        ..Default::default()
    };
    let _ = execute_dag(tmp.path(), "obs-wf", &procedure, &opts).await;
    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![
            (StepEventKind::Started, 0),
            (StepEventKind::Failed, 0),
            (StepEventKind::Started, 1),
            (StepEventKind::Done, 1),
        ],
        "the caller's observer: every event of both tries, once each"
    );
    let record = crate::run_status::store::load(tmp.path(), "run-obs")
        .unwrap()
        .expect("recorded");
    assert_eq!(record.steps.len(), 1);
    assert_eq!(record.steps[0].attempt, StepAttempt::new(0, 1, false));
    assert_eq!(record.steps[0].state, crate::run_status::State::Done);
}

/// S3: a run with no `run_id` that re-ran a failed step finds that rerun's
/// success on the next resume instead of running the step again.
#[tokio::test]
async fn a_run_without_run_id_resumes_past_a_rerun_success() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (_svc, cid) = channel(tmp.path(), "s3-wf");
    let tried = tmp.path().join("tried");
    let runs = tmp.path().join("runs");
    let procedure = Procedure {
        variables: vec![],
        steps: vec![ProcedureStep {
            id: Some("s0".to_string()),
            description: "fails once".to_string(),
            command: Some(format!(
                "echo x >> '{r}'; if [ -e '{t}' ]; then echo ok; \
                 else touch '{t}'; exit 1; fi",
                r = runs.display(),
                t = tried.display()
            )),
            ..Default::default()
        }],
    };
    let opts = DagExecOptions {
        channel_id: Some(cid),
        yes: true,
        ..Default::default()
    };
    let _ = execute_dag(tmp.path(), "s3-wf", &procedure, &opts).await;
    assert_eq!(lines(&runs), 1, "fails");
    let _ = execute_dag(tmp.path(), "s3-wf", &procedure, &opts).await;
    assert_eq!(lines(&runs), 2, "resume re-runs it, and it succeeds");
    let _ = execute_dag(tmp.path(), "s3-wf", &procedure, &opts).await;
    assert_eq!(lines(&runs), 2, "the next resume skips it");
}
