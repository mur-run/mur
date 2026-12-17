//! `on_failure: skip` on a DAG step: the run carries on past the failure, the
//! run record still says the step failed, and a dependent is told so instead
//! of silently missing the output (the fleet `procedure:` relies on this).

use super::*;
use mur_common::skill::manifest::FailureAction;

fn step(id: &str, deps: &[&str], cmd: &str, on_failure: FailureAction) -> ProcedureStep {
    ProcedureStep {
        id: Some(id.to_string()),
        depends_on: deps.iter().map(|s| s.to_string()).collect(),
        command: Some(cmd.to_string()),
        description: format!("step {id}"),
        on_failure,
        ..Default::default()
    }
}

async fn run(steps: Vec<ProcedureStep>, run_id: &str) -> (tempfile::TempDir, PipelineOutput) {
    let tmp = tempfile::tempdir().unwrap();
    let procedure = Procedure {
        variables: vec![],
        steps,
    };
    let opts = DagExecOptions {
        run_id: run_id.into(),
        run_kind: Some(crate::run_status::RunKind::Workflow),
        run_label: "on_failure run".into(),
        yes: true,
        ..Default::default()
    };
    let out = execute_dag(tmp.path(), "on-failure", &procedure, &opts)
        .await
        .unwrap();
    (tmp, out)
}

#[tokio::test]
async fn skipped_failure_lets_siblings_and_dependents_run() {
    use crate::run_status::{State, store};

    let (tmp, out) = run(
        vec![
            step("fix0", &[], "exit 3", FailureAction::Skip),
            step("fix1", &[], "echo ok", FailureAction::Abort),
            step(
                "report",
                &["fix0", "fix1"],
                "echo report",
                FailureAction::Abort,
            ),
        ],
        "run-skip",
    )
    .await;
    assert_eq!(out.status, PipelineStatus::Success, "{out:?}");
    assert_eq!(out.exit_code, 0);

    let rec = store::load(tmp.path(), "run-skip").unwrap().unwrap();
    let state = |id: &str| rec.steps.iter().find(|s| s.id == id).unwrap().state;
    assert_eq!(
        state("fix0"),
        State::Failed,
        "a skip must not rewrite history"
    );
    assert_eq!(state("fix1"), State::Done);
    assert_eq!(state("report"), State::Done, "the dependent still ran");
}

#[tokio::test]
async fn default_abort_still_fails_the_run_before_dependents() {
    use crate::run_status::store;

    let (tmp, out) = run(
        vec![
            step("fix0", &[], "exit 3", FailureAction::default()),
            step("report", &["fix0"], "echo report", FailureAction::Abort),
        ],
        "run-abort",
    )
    .await;
    assert_eq!(out.status, PipelineStatus::Failed);

    let rec = store::load(tmp.path(), "run-abort").unwrap().unwrap();
    let report = rec.steps.iter().find(|s| s.id == "report");
    assert!(
        report.is_none_or(|s| s.started_at.is_none()),
        "report must not have started after an abort: {report:?}"
    );
}

#[test]
fn skipped_failure_note_leads_with_the_marker() {
    let n = skipped_failure_note(3, "cargo: no space left on device");
    assert!(
        n.starts_with("[FAILED: exit 3; skipped by on_failure: skip]\n"),
        "{n}"
    );
    assert!(n.ends_with("no space left on device"));
    assert_eq!(
        skipped_failure_note(1, "  \n"),
        "[FAILED: exit 1; skipped by on_failure: skip]"
    );
}

#[test]
fn a_dependent_delegate_sees_the_failure_marker() {
    let mut report = step("report", &["fix0", "fix1"], "", FailureAction::Abort);
    report.command = None;
    report.delegate_to = Some("pm".into());
    report.intent = Some("summarise the night".into());
    let outputs: HashMap<String, String> = [
        ("fix0".to_string(), skipped_failure_note(3, "disk full")),
        ("fix1".to_string(), "PR #1 opened".to_string()),
    ]
    .into();
    thread_dep_outputs(&mut report, &outputs, None);
    let intent = report.intent.unwrap();
    assert!(intent.contains("--- output of dependency step fix0 ---\n[FAILED: exit 3"));
    assert!(intent.contains("PR #1 opened"));
}
