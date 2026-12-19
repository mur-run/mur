//! #2962: a step that failed on attempt 0 and succeeded on a retry records its
//! success under `result#a1`. The resume cursor must still treat it as done:
//! skip it, and hand its recorded output on to dependents.
//!
//! Unix-only: the steps are POSIX shell (`touch`, `[ -e ]`).

use super::*;

/// A step that succeeded only on retry records its result under `result#a1`,
/// but the resume cursor looks up the attempt-0 key `result`. A resumed run
/// must still skip it.
#[tokio::test]
async fn a_step_that_succeeded_on_retry_is_skipped_on_resume() {
    use mur_common::skill::manifest::{FailureAction, RetryConfig};

    let tmp = tempfile::TempDir::new().unwrap();
    crate::channel_writer::plant_writer_identity(tmp.path());
    let svc = mur_channel::ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_workflow(
            "retry-resume-wf",
            mur_channel::service::ChannelOwner::Legacy,
        )
        .unwrap();
    let tried = tmp.path().join("tried");
    let runs = tmp.path().join("s0-runs");

    let procedure = Procedure {
        variables: vec![],
        steps: vec![
            ProcedureStep {
                id: Some("s0".to_string()),
                description: "flaky".to_string(),
                command: Some(format!(
                    "echo x >> '{r}'; if [ -e '{t}' ]; then echo retry-ok-99; \
                     else touch '{t}'; exit 1; fi",
                    r = runs.display(),
                    t = tried.display()
                )),
                on_failure: FailureAction::Retry,
                retry: Some(RetryConfig {
                    max_retries: 2,
                    backoff_secs: None,
                }),
                ..Default::default()
            },
            ProcedureStep {
                id: Some("d1".to_string()),
                description: "use s0".to_string(),
                depends_on: vec!["s0".to_string()],
                delegate_to: Some("absent-member".to_string()),
                ..Default::default()
            },
        ],
    };
    let opts = DagExecOptions {
        channel_id: Some(ch.id.clone()),
        run_id: "run-retry-resume".into(),
        yes: true,
        ..Default::default()
    };

    let _ = execute_dag(tmp.path(), "retry-resume-wf", &procedure, &opts).await;
    let after_first = std::fs::read_to_string(&runs).unwrap().lines().count();
    assert_eq!(
        after_first, 2,
        "first run: failed attempt + successful retry"
    );

    let _ = execute_dag(tmp.path(), "retry-resume-wf", &procedure, &opts).await;
    assert_eq!(
        std::fs::read_to_string(&runs).unwrap().lines().count(),
        after_first,
        "resumed run must skip s0 (it already succeeded on retry), not run it again"
    );
    let goals = delegated_goals(&svc, &ch.id);
    assert_eq!(goals.len(), 2, "d1 dispatched once per run; got {goals:?}");
    assert!(
        goals[1].contains("retry-ok-99"),
        "resumed run: s0 was skipped, yet d1 must get its retry's output: {:?}",
        goals[1]
    );
}

/// The goals of every delegation dispatched on `cid`, in order.
fn delegated_goals(svc: &mur_channel::ChannelService, cid: &str) -> Vec<String> {
    svc.load_events(cid)
        .unwrap()
        .iter()
        .filter(|e| e.kind == mur_common::channel::EventKind::Delegation)
        .filter_map(|e| e.payload["goal"].as_str().map(str::to_string))
        .collect()
}

/// A fresh channel under `home` with a writer identity, and a one-step
/// procedure whose step `s0` appends a line to `runs` each time it runs.
fn one_counting_step(
    home: &std::path::Path,
    wf: &str,
) -> (
    mur_channel::ChannelService,
    String,
    std::path::PathBuf,
    Procedure,
) {
    crate::channel_writer::plant_writer_identity(home);
    let svc = mur_channel::ChannelService::open(home).unwrap();
    let ch = svc
        .create_for_workflow(wf, mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    let runs = home.join("s0-runs");
    let procedure = Procedure {
        variables: vec![],
        steps: vec![ProcedureStep {
            id: Some("s0".to_string()),
            description: "count".to_string(),
            command: Some(format!("echo x >> '{}'", runs.display())),
            on_failure: mur_common::skill::manifest::FailureAction::Retry,
            retry: Some(mur_common::skill::manifest::RetryConfig {
                max_retries: 2,
                backoff_secs: None,
            }),
            ..Default::default()
        }],
    };
    (svc, ch.id, runs, procedure)
}

fn runs_of(runs: &std::path::Path) -> usize {
    std::fs::read_to_string(runs).map_or(0, |s| s.lines().count())
}

/// Record a `ToolResult` for `s0` the way a build before #2962 did: under
/// the bare attempt key, with no `run_id` in the payload.
fn plant_legacy_result(
    home: &std::path::Path,
    svc: &mur_channel::ChannelService,
    cid: &str,
    run_id: &str,
    suffix: &str,
    success: bool,
) {
    crate::channel_writer::append_as_writer(
        svc,
        home,
        cid,
        crate::channel_writer::Authorship::system(),
        mur_common::channel::EventKind::ToolResult,
        serde_json::json!({
            "step_id": "s0", "exit_code": i32::from(!success), "success": success,
            "output": "legacy-out", "truncated": false,
        }),
        Some(idem_key(cid, run_id, "s0", suffix)),
    )
    .unwrap();
}

/// A run recorded before results carried a `run_id`, whose step succeeded
/// only on its first retry (`result#a1`), resumes without running it again.
#[tokio::test]
async fn a_legacy_retry_success_without_run_id_is_skipped_on_resume() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (svc, cid, runs, procedure) = one_counting_step(tmp.path(), "legacy-retry-wf");
    let run_id = "run-legacy-retry";
    plant_legacy_result(tmp.path(), &svc, &cid, run_id, "result", false);
    plant_legacy_result(tmp.path(), &svc, &cid, run_id, "result#a1", true);
    let opts = DagExecOptions {
        channel_id: Some(cid),
        run_id: run_id.into(),
        yes: true,
        ..Default::default()
    };
    let _ = execute_dag(tmp.path(), "legacy-retry-wf", &procedure, &opts).await;
    assert_eq!(
        runs_of(&runs),
        0,
        "s0 already succeeded on retry: not run again"
    );
}

/// "Latest" means highest `seq`, not last line read: a log whose lines are
/// out of order must not let an older success hide a later failure.
#[tokio::test]
async fn the_latest_result_is_judged_by_seq_not_line_order() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (svc, cid, runs, procedure) = one_counting_step(tmp.path(), "seq-order-wf");
    let run_id = "run-seq-order";
    plant_legacy_result(tmp.path(), &svc, &cid, run_id, "result", true);
    plant_legacy_result(tmp.path(), &svc, &cid, run_id, "result#a1", false);
    let log = mur_channel::ChannelStore::new(tmp.path())
        .events_path(&cid)
        .unwrap();
    let mut lines: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    lines.reverse();
    std::fs::write(&log, lines.join("\n") + "\n").unwrap();

    let opts = DagExecOptions {
        channel_id: Some(cid),
        run_id: run_id.into(),
        yes: true,
        ..Default::default()
    };
    let _ = execute_dag(tmp.path(), "seq-order-wf", &procedure, &opts).await;
    assert_eq!(
        runs_of(&runs),
        1,
        "the latest row (by seq) failed: s0 runs again"
    );
}

/// An unreadable history is not an empty one: the step must not start, or a
/// resume would repeat every step the run already finished.
#[tokio::test]
async fn an_unreadable_history_fails_the_step_without_running_it() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (_svc, cid, runs, procedure) = one_counting_step(tmp.path(), "unreadable-wf");
    let log = mur_channel::ChannelStore::new(tmp.path())
        .events_path(&cid)
        .unwrap();
    let _ = std::fs::remove_file(&log);
    std::fs::create_dir_all(&log).unwrap();

    let opts = DagExecOptions {
        channel_id: Some(cid),
        run_id: "run-unreadable".into(),
        yes: true,
        ..Default::default()
    };
    let out = execute_dag(tmp.path(), "unreadable-wf", &procedure, &opts).await;
    assert!(
        !matches!(&out, Ok(o) if o.status == PipelineStatus::Success),
        "a step that could not read its history must not report success"
    );
    assert_eq!(runs_of(&runs), 0, "s0 must not run blind");
}

/// A step whose recorded result failed runs again on resume; that run's
/// success must be persisted (not deduped against the failed row's key), so
/// the next resume skips it.
#[tokio::test]
async fn a_rerun_after_a_recorded_failure_persists_its_success() {
    use mur_common::channel::EventKind;

    let tmp = tempfile::TempDir::new().unwrap();
    crate::channel_writer::plant_writer_identity(tmp.path());
    let svc = mur_channel::ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_workflow(
            "fail-then-ok-wf",
            mur_channel::service::ChannelOwner::Legacy,
        )
        .unwrap();
    let tried = tmp.path().join("tried");
    let runs = tmp.path().join("s0-runs");

    let procedure = Procedure {
        variables: vec![],
        steps: vec![ProcedureStep {
            id: Some("s0".to_string()),
            description: "fails once, no retry".to_string(),
            command: Some(format!(
                "echo x >> '{r}'; if [ -e '{t}' ]; then echo ok-after-resume; \
                 else touch '{t}'; exit 1; fi",
                r = runs.display(),
                t = tried.display()
            )),
            ..Default::default()
        }],
    };
    let opts = DagExecOptions {
        channel_id: Some(ch.id.clone()),
        run_id: "run-fail-then-ok".into(),
        yes: true,
        ..Default::default()
    };
    let count = || std::fs::read_to_string(&runs).unwrap().lines().count();

    let _ = execute_dag(tmp.path(), "fail-then-ok-wf", &procedure, &opts).await;
    assert_eq!(count(), 1, "first run: one failed attempt");
    let _ = execute_dag(tmp.path(), "fail-then-ok-wf", &procedure, &opts).await;
    assert_eq!(count(), 2, "resume re-runs the failed step");

    let results: Vec<bool> = svc
        .load_events(&ch.id)
        .unwrap()
        .iter()
        .filter(|e| {
            e.kind == EventKind::ToolResult
                && e.payload.get("step_id").and_then(|v| v.as_str()) == Some("s0")
        })
        .map(|e| e.payload.get("success").and_then(|v| v.as_bool()) == Some(true))
        .collect();
    assert_eq!(
        results,
        vec![false, true],
        "the rerun's success is recorded"
    );

    let _ = execute_dag(tmp.path(), "fail-then-ok-wf", &procedure, &opts).await;
    assert_eq!(count(), 2, "a third run skips the now-completed step");
}
