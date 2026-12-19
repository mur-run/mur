//! #2962: a step that failed on attempt 0 and succeeded on a retry records its
//! success under `result#a1`. The resume cursor must still treat it as done:
//! skip it, and hand its recorded output on to dependents.

use super::*;

/// A step that succeeded only on retry records its result under `result#a1`,
/// but the resume cursor looks up the attempt-0 key `result`. A resumed run
/// must still skip it.
#[tokio::test]
async fn a_step_that_succeeded_on_retry_is_skipped_on_resume() {
    use mur_common::channel::EventKind;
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
