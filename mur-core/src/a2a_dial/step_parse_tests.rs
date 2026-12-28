use super::{StepEvent, parse_step, parse_step_tokens};

#[test]
fn step_tokens_parses_and_a_frame_without_a_count_is_dropped() {
    let p = serde_json::json!({ "step_id": "s1", "task_id": "t1", "tokens": 100 });
    match parse_step_tokens(&p) {
        Some(StepEvent::Tokens {
            step_id,
            task_id,
            tokens,
        }) => {
            assert_eq!(
                (step_id.as_str(), task_id.as_str(), tokens),
                ("s1", "t1", 100)
            );
        }
        other => panic!("expected Tokens, got {other:?}"),
    }
    assert!(parse_step_tokens(&serde_json::json!({ "step_id": "s1" })).is_none());
}

#[test]
fn parses_started() {
    let p = serde_json::json!({
        "step_id": "s1",
        "task_id": "t1",
        "name": "edit",
        "args": { "path": "a.rs" }
    });
    match parse_step(&p, false) {
        StepEvent::Started {
            step_id,
            task_id,
            name,
            args,
        } => {
            assert_eq!(step_id, "s1");
            assert_eq!(task_id, "t1");
            assert_eq!(name, "edit");
            assert_eq!(args["path"], "a.rs");
        }
        other => panic!("expected Started, got {other:?}"),
    }
}

#[test]
fn parses_completed() {
    let p = serde_json::json!({
        "step_id": "s2",
        "task_id": "t2",
        "ok": true,
        "output": "done",
        "truncated": false,
        "full_len": 4u64,
        "error": null,
        "duration_ms": 123u64,
        "denied": false,
        "running": false
    });
    match parse_step(&p, true) {
        StepEvent::Completed {
            step_id,
            task_id,
            ok,
            output,
            truncated,
            full_len,
            error,
            duration_ms,
            denied,
            running,
        } => {
            assert_eq!(step_id, "s2");
            assert_eq!(task_id, "t2");
            assert!(ok);
            assert_eq!(output, "done");
            assert!(!truncated);
            assert_eq!(full_len, 4);
            assert!(error.is_none());
            assert_eq!(duration_ms, 123);
            assert!(!denied);
            assert!(!running);
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
fn parses_completed_running_flag() {
    let p = serde_json::json!({
        "step_id": "s3", "task_id": "t3", "ok": true, "output": "…",
        "truncated": false, "full_len": 1u64, "error": null,
        "duration_ms": 30000u64, "denied": false, "running": true
    });
    match parse_step(&p, true) {
        StepEvent::Completed { running, ok, .. } => {
            assert!(running);
            assert!(ok, "a yield is not an error");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn approval_extended_parses_and_a_frame_without_timeout_is_dropped() {
    let p = serde_json::json!({
        "batch_id": "b", "task_id": "t1", "hitl_ids": ["h1", "h2"], "timeout_ms": 5
    });
    match super::parse_approval_extended(&p) {
        Some(StepEvent::ApprovalExtended {
            task_id,
            hitl_ids,
            timeout_ms,
            reason,
        }) => assert_eq!(
            (task_id.as_str(), hitl_ids, timeout_ms, reason),
            (
                "t1",
                vec!["h1".to_string(), "h2".to_string()],
                5,
                super::ParkReason::Unknown
            ),
            "no `reason` (an older runtime) reads as neither timeout nor background"
        ),
        other => panic!("expected ApprovalExtended, got {other:?}"),
    }
    let no_timeout = serde_json::json!({ "task_id": "t1", "hitl_ids": [] });
    assert!(super::parse_approval_extended(&no_timeout).is_none());
}

/// Review of #2838: `reason` tells a timeout park from a background one.
#[test]
fn approval_extended_reads_the_reason() {
    let with = |r: &str| {
        let p = serde_json::json!({
            "task_id": "t", "hitl_ids": ["h"], "timeout_ms": 1, "reason": r
        });
        match super::parse_approval_extended(&p) {
            Some(StepEvent::ApprovalExtended { reason, .. }) => reason,
            other => panic!("{other:?}"),
        }
    };
    use super::ParkReason;
    use mur_agent_runtime::hitl::batch::{EXTENDED_REASON_BACKGROUND, EXTENDED_REASON_TIMEOUT};
    assert_eq!(with(EXTENDED_REASON_TIMEOUT), ParkReason::Timeout);
    assert_eq!(with(EXTENDED_REASON_BACKGROUND), ParkReason::Background);
    assert_eq!(with("snoozed"), ParkReason::Unknown, "an unknown reason");
}

#[test]
fn reviewer_released_parses_and_a_frame_without_an_id_is_dropped() {
    let p = serde_json::json!({ "task_id": "t1", "hitl_id": "h1", "label": "rm x" });
    assert!(matches!(
        super::parse_reviewer_released(&p),
        Some(StepEvent::ReviewerReleased { hitl_id, .. }) if hitl_id == "h1"
    ));
    let no_id = serde_json::json!({ "task_id": "t1", "label": "rm x" });
    assert!(super::parse_reviewer_released(&no_id).is_none());
}
