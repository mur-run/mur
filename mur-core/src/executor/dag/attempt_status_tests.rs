//! #2954: the run record says which attempt of each step is current, so
//! `mur fleet status` can tell a retry, a rerun and a reused result apart.
//!
//! Unix-only: the steps are POSIX shell.

use super::*;
use crate::run_status::{RunKind, StepAttempt};

fn attempts(home: &Path, run_id: &str) -> Vec<(String, StepAttempt)> {
    crate::run_status::store::load(home, run_id)
        .unwrap()
        .expect("the run is recorded")
        .steps
        .into_iter()
        .map(|s| (s.id, s.attempt))
        .collect()
}

fn attempt_of(home: &Path, run_id: &str, sid: &str) -> StepAttempt {
    attempts(home, run_id)
        .into_iter()
        .find_map(|(id, a)| (id == sid).then_some(a))
        .unwrap_or_else(|| panic!("step {sid} not in the record"))
}

#[tokio::test]
async fn the_record_names_the_current_attempt_of_each_step() {
    use mur_common::skill::manifest::{FailureAction, RetryConfig};

    let tmp = tempfile::TempDir::new().unwrap();
    crate::channel_writer::plant_writer_identity(tmp.path());
    let svc = mur_channel::ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_workflow("attempt-wf", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    let tried = tmp.path().join("tried");
    let procedure = Procedure {
        variables: vec![],
        steps: vec![
            ProcedureStep {
                id: Some("s0".to_string()),
                description: "flaky".to_string(),
                command: Some(format!(
                    "if [ -e '{t}' ]; then echo ok; else touch '{t}'; exit 1; fi",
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
                id: Some("s1".to_string()),
                description: "steady".to_string(),
                command: Some("echo steady".to_string()),
                depends_on: vec!["s0".to_string()],
                ..Default::default()
            },
        ],
    };
    let run_id = "run-attempts";
    let mut opts = DagExecOptions {
        channel_id: Some(ch.id.clone()),
        run_id: run_id.into(),
        run_kind: Some(RunKind::Job),
        yes: true,
        ..Default::default()
    };

    // First run: s0 fails once and succeeds on its first retry.
    let _ = execute_dag(tmp.path(), "attempt-wf", &procedure, &opts).await;
    assert_eq!(
        attempt_of(tmp.path(), run_id, "s0"),
        StepAttempt {
            retry: 1,
            ..Default::default()
        }
    );
    assert!(attempt_of(tmp.path(), run_id, "s1").is_first());

    // Plain resume: both reuse what the first run recorded.
    let _ = execute_dag(tmp.path(), "attempt-wf", &procedure, &opts).await;
    let reused = StepAttempt {
        reused: true,
        ..Default::default()
    };
    assert_eq!(attempt_of(tmp.path(), run_id, "s0"), reused);
    assert_eq!(attempt_of(tmp.path(), run_id, "s1"), reused);

    // `--rerun s1`: s1 runs as rerun 1; s0 still reuses generation 0.
    opts.rerun = ["s1".to_string()].into_iter().collect();
    let _ = execute_dag(tmp.path(), "attempt-wf", &procedure, &opts).await;
    assert_eq!(attempt_of(tmp.path(), run_id, "s0"), reused);
    assert_eq!(
        attempt_of(tmp.path(), run_id, "s1"),
        StepAttempt {
            rerun: 1,
            ..Default::default()
        }
    );

    // A later plain resume reports s1's reused result as that rerun's.
    opts.rerun.clear();
    let _ = execute_dag(tmp.path(), "attempt-wf", &procedure, &opts).await;
    assert_eq!(
        attempt_of(tmp.path(), run_id, "s1"),
        StepAttempt {
            rerun: 1,
            reused: true,
            ..Default::default()
        }
    );
}

#[test]
fn attempt_labels_read_as_the_status_line_shows_them() {
    let a = |rerun, retry, reused| StepAttempt {
        rerun,
        retry,
        reused,
    };
    assert_eq!(a(0, 0, false).label(), None);
    assert_eq!(a(0, 2, false).label().as_deref(), Some("retry 2"));
    assert_eq!(a(1, 0, false).label().as_deref(), Some("rerun 1"));
    assert_eq!(a(1, 2, false).label().as_deref(), Some("rerun 1 · retry 2"));
    assert_eq!(a(0, 0, true).label().as_deref(), Some("reused"));
    assert_eq!(a(3, 0, true).label().as_deref(), Some("reused (rerun 3)"));
}
