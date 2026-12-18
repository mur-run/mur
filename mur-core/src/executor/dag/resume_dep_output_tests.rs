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

    // The first run must fail at d1, or the second run would not be a resume.
    let first = execute_dag(tmp.path(), "resume-out-wf", &procedure, &opts).await;
    assert!(
        !matches!(&first, Ok(o) if o.status == PipelineStatus::Success),
        "d1 dials an absent member, so the first run cannot succeed"
    );
    let _ = execute_dag(tmp.path(), "resume-out-wf", &procedure, &opts).await;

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
        super::recorded::recorded_output(&full),
        ("short".to_string(), false)
    );

    let flagged = serde_json::json!({"output": "abc…", "truncated": true});
    assert!(super::recorded::recorded_output(&flagged).1);

    // Rows recorded before the flag existed: judged by excerpt shape. Built
    // with the writer's own excerpt, so a change to its format breaks this.
    let (legacy_cut, _) = output_excerpt(&"x".repeat(CHANNEL_EXCERPT_MAX_CHARS + 1));
    let legacy = serde_json::json!({"output": legacy_cut});
    assert!(super::recorded::recorded_output(&legacy).1);
    let legacy_short = serde_json::json!({"output": "fine…"});
    assert!(!super::recorded::recorded_output(&legacy_short).1);
}

#[test]
fn output_excerpt_flags_truncation_exactly_past_the_cap() {
    let at_cap = "é".repeat(CHANNEL_EXCERPT_MAX_CHARS);
    assert_eq!(output_excerpt(&at_cap), (at_cap.clone(), false));

    let over = "é".repeat(CHANNEL_EXCERPT_MAX_CHARS + 1);
    let (excerpt, truncated) = output_excerpt(&over);
    assert!(truncated);
    assert_eq!(excerpt.chars().count(), CHANNEL_EXCERPT_MAX_CHARS + 1);
    assert!(excerpt.ends_with('…'));

    // A legacy row (no flag) holding a full-length output is not an excerpt.
    let legacy_full = serde_json::json!({"output": at_cap});
    assert!(!super::recorded::recorded_output(&legacy_full).1);
}

#[test]
fn a_recorded_result_without_output_text_is_warned_about() {
    for payload in [
        serde_json::json!({"success": true}),
        serde_json::json!({"success": true, "output": 42}),
        serde_json::json!({"success": true, "output": null}),
    ] {
        let w = recorded_output_warning("s0", &payload).expect("warned");
        assert!(w.contains("s0") && w.contains("no output text"), "{w}");
    }
    let cut = serde_json::json!({"output": "abc…", "truncated": true});
    assert!(
        recorded_output_warning("s0", &cut)
            .unwrap()
            .contains("excerpt")
    );
    let fine = serde_json::json!({"output": "ok", "truncated": false});
    assert_eq!(recorded_output_warning("s0", &fine), None);
}

/// The skipped step's recorded output also reaches a *command* dependent's
/// run: it is part of the run's output, and the dependent runs after it.
#[tokio::test]
async fn resumed_run_keeps_a_skipped_steps_output_ahead_of_a_command_dependent() {
    let tmp = tempfile::TempDir::new().unwrap();
    crate::channel_writer::plant_writer_identity(tmp.path());
    let svc = mur_channel::ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_workflow("resume-cmd-wf", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    let gate = tmp.path().join("gate");
    let runs = tmp.path().join("s0-runs");

    // s0 always succeeds (and counts its runs); c1 fails until `gate` exists.
    let procedure = Procedure {
        variables: vec![],
        steps: vec![
            ProcedureStep {
                id: Some("s0".to_string()),
                description: "step s0".to_string(),
                command: Some(format!(
                    "echo x >> '{}'; echo upstream-marker-77",
                    runs.display()
                )),
                ..Default::default()
            },
            ProcedureStep {
                id: Some("c1".to_string()),
                description: "use s0".to_string(),
                depends_on: vec!["s0".to_string()],
                command: Some(format!(
                    "test -e '{}' && echo dependent-ran",
                    gate.display()
                )),
                ..Default::default()
            },
        ],
    };
    let opts = DagExecOptions {
        channel_id: Some(ch.id.clone()),
        run_id: "run-resume-cmd".into(),
        yes: true,
        ..Default::default()
    };

    let first = execute_dag(tmp.path(), "resume-cmd-wf", &procedure, &opts).await;
    assert!(
        !matches!(&first, Ok(o) if o.status == PipelineStatus::Success),
        "c1 fails while the gate is shut"
    );
    std::fs::write(&gate, "").unwrap();
    let second = execute_dag(tmp.path(), "resume-cmd-wf", &procedure, &opts)
        .await
        .unwrap();

    assert_eq!(second.status, PipelineStatus::Success);
    let out = second.output_text.unwrap_or_default();
    assert!(
        out.contains("upstream-marker-77"),
        "skipped s0's output kept: {out:?}"
    );
    assert!(out.contains("dependent-ran"), "{out:?}");
    assert_eq!(
        std::fs::read_to_string(&runs).unwrap().lines().count(),
        1,
        "s0 was skipped by the resume cursor, not run again"
    );
}

/// A step that failed and then succeeded on retry hands the *retry's* output
/// to its delegated dependent — never the failed attempt's.
#[tokio::test]
async fn a_retried_steps_successful_output_reaches_its_dependent() {
    use mur_common::channel::EventKind;
    use mur_common::skill::manifest::{FailureAction, RetryConfig};

    let tmp = tempfile::TempDir::new().unwrap();
    crate::channel_writer::plant_writer_identity(tmp.path());
    let svc = mur_channel::ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_workflow("retry-out-wf", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    let tried = tmp.path().join("tried");

    // First attempt: prints a failure marker and exits 1. Retry: succeeds.
    let procedure = Procedure {
        variables: vec![],
        steps: vec![
            ProcedureStep {
                id: Some("s0".to_string()),
                description: "flaky".to_string(),
                command: Some(format!(
                    "if [ -e '{t}' ]; then echo retry-ok-88; else touch '{t}'; \
                     echo first-try-failed; exit 1; fi",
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
        run_id: "run-retry-out".into(),
        yes: true,
        ..Default::default()
    };
    let _ = execute_dag(tmp.path(), "retry-out-wf", &procedure, &opts).await;

    let events = svc.load_events(&ch.id).unwrap();
    let results: Vec<bool> = events
        .iter()
        .filter(|e| e.kind == EventKind::ToolResult && e.payload["step_id"] == "s0")
        .filter_map(|e| e.payload["success"].as_bool())
        .collect();
    assert_eq!(results, vec![false, true], "both attempts recorded");
    let goal = events
        .iter()
        .find(|e| e.kind == EventKind::Delegation)
        .and_then(|e| e.payload["goal"].as_str())
        .expect("d1 dispatched");
    assert!(goal.contains("retry-ok-88"), "{goal:?}");
    assert!(!goal.contains("first-try-failed"), "{goal:?}");
}
