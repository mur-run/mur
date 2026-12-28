use super::*;
use chrono::{TimeZone, Utc};
use mur_common::a2a::{ArtifactInfo, Message, MessagePart, TaskError};

fn record() -> TaskRecord {
    TaskRecord {
        state: TaskState::Completed,
        context_id: "ctx-1".into(),
        updated_at: Utc.with_ymd_and_hms(2026, 12, 13, 8, 30, 5).unwrap(),
        turn: 1,
    }
}

fn msg(role: &str, text: &str) -> Message {
    Message {
        role: role.into(),
        parts: vec![MessagePart::Text { text: text.into() }],
    }
}

fn task() -> Task {
    Task {
        id: "t-1".into(),
        state: TaskState::Completed,
        messages: vec![msg("user", "hi"), msg("agent", "hello")],
        created_at: String::new(),
        completed_at: None,
        error: None,
        usage: None,
        artifacts: Some(vec![ArtifactInfo {
            path: "/w/out.md".into(),
            mime_type: "text/markdown".into(),
            sha256: Some("ab".into()),
            size_bytes: 3,
        }]),
    }
}

#[test]
fn a_full_task_carries_history_artifacts_and_metadata() {
    let t = task();
    let v = to_v1_task_full(
        "t-1",
        &record(),
        Some(&t),
        Some(json!({"n": 1})),
        V1TaskView::FULL,
    );
    assert_eq!(v["history"].as_array().unwrap().len(), 2);
    assert_eq!(v["history"][0]["role"], "ROLE_USER");
    assert_eq!(v["history"][1]["parts"][0]["text"], "hello");
    assert_eq!(v["artifacts"][0]["artifactId"], "t-1-reply");
    assert_eq!(v["artifacts"][0]["parts"][0]["text"], "hello");
    let file = &v["artifacts"][1];
    assert_eq!(file["parts"][0]["url"], "file:///w/out.md");
    assert_eq!(file["parts"][0]["mediaType"], "text/markdown");
    assert_eq!(file["metadata"]["sha256"], "ab");
    assert_eq!(v["metadata"]["usage"]["n"], 1);
}

#[test]
fn history_length_keeps_the_last_messages_and_zero_keeps_none() {
    let t = task();
    let view = |n| V1TaskView {
        history_length: Some(n),
        artifacts: false,
    };
    let one = to_v1_task_full("t-1", &record(), Some(&t), None, view(1));
    assert_eq!(one["history"].as_array().unwrap().len(), 1);
    assert_eq!(
        one["history"][0]["messageId"], "t-1-m1",
        "the last one, by its own index"
    );
    assert!(one.get("artifacts").is_none(), "not asked for");
    let none = to_v1_task_full("t-1", &record(), Some(&t), None, view(0));
    assert_eq!(none["history"], json!([]));
}

#[test]
fn a_failed_task_names_its_error_in_metadata() {
    let mut t = task();
    t.messages.truncate(1);
    t.artifacts = None;
    t.error = Some(TaskError {
        code: "boom".into(),
        message: "it broke".into(),
        recoverable: false,
        details: None,
    });
    let v = to_v1_task_full("t-1", &record(), Some(&t), None, V1TaskView::FULL);
    assert_eq!(v["metadata"][ERROR_KEY]["code"], "boom");
    assert_eq!(v["artifacts"], json!([]), "no reply, no artifact");
}

#[test]
fn a_task_with_no_recorded_contents_still_has_the_fields() {
    let v = to_v1_task_full("t-1", &record(), None, None, V1TaskView::FULL);
    assert_eq!(v["history"], json!([]));
    assert_eq!(v["artifacts"], json!([]));
    assert!(v.get("metadata").is_none());
}
