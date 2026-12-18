//! #2954: when the resume cursor skips a step whose ToolResult is already
//! recorded, the step's output must still reach its dependents. The skip path
//! returns an empty `output_text`, and only non-empty outputs enter
//! `completed_outputs`, so a delegated dependent dispatched in the resumed run
//! receives its sub-goal WITHOUT the upstream output it depends on.

use super::*;

#[tokio::test]
async fn resumed_run_threads_a_skipped_steps_output_into_its_delegated_dependent() {
    use mur_channel::ChannelService;
    use mur_common::channel::EventKind;

    let tmp = tempfile::TempDir::new().unwrap();
    crate::channel_writer::plant_writer_identity(tmp.path());
    let svc = ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_workflow("resume-out-wf", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();

    // s0 succeeds in the first run (its ToolResult is recorded). d1 delegates
    // to a member that is not running, so the dial fails after its Delegation
    // event is written and no ToolResult is recorded: the second run skips s0
    // via the resume cursor and dispatches d1 again.
    let procedure = Procedure {
        variables: vec![],
        steps: vec![
            ProcedureStep {
                id: Some("s0".to_string()),
                description: "step s0".to_string(),
                command: Some("echo upstream-marker-42".to_string()),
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
        run_id: "run-resume-out".into(),
        yes: true,
        ..Default::default()
    };

    for _ in 0..2 {
        let _ = execute_dag(tmp.path(), "resume-out-wf", &procedure, &opts).await;
    }

    let goals: Vec<String> = svc
        .load_events(&ch.id)
        .unwrap()
        .iter()
        .filter(|e| e.kind == EventKind::Delegation)
        .filter_map(|e| e.payload["goal"].as_str().map(str::to_string))
        .collect();
    assert_eq!(goals.len(), 2, "d1 dispatched once per run; got {goals:?}");
    assert!(
        goals[0].contains("upstream-marker-42"),
        "first run: s0 ran live and its output was threaded: {:?}",
        goals[0]
    );
    assert!(
        goals[1].contains("upstream-marker-42"),
        "resumed run: s0 was skipped, yet d1 must still receive its output: {:?}",
        goals[1]
    );
}

#[test]
fn recorded_output_reports_an_excerpt_as_truncated() {
    let full = serde_json::json!({"output": "short", "truncated": false});
    assert_eq!(
        super::step::recorded_output(&full),
        ("short".to_string(), false)
    );

    let flagged = serde_json::json!({"output": "abc…", "truncated": true});
    assert!(super::step::recorded_output(&flagged).1);

    // Rows recorded before the flag existed: judged by excerpt shape.
    let legacy_cut = format!("{}…", "x".repeat(CHANNEL_EXCERPT_MAX_CHARS));
    let legacy = serde_json::json!({"output": legacy_cut});
    assert!(super::step::recorded_output(&legacy).1);
    let legacy_short = serde_json::json!({"output": "fine…"});
    assert!(!super::step::recorded_output(&legacy_short).1);
}
