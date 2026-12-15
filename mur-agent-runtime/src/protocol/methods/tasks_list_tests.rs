use super::*;
use crate::task_runner::TaskRunner;
use mur_common::a2a::TaskState;

fn ctx(wire: WireVersion) -> RequestContext {
    RequestContext {
        wire,
        ..RequestContext::owner()
    }
}

/// A runner holding tasks `t0`..`t{n-1}` (oldest first), all in `conv`.
fn runner_with(n: usize) -> Arc<TaskRunner> {
    let r = Arc::new(TaskRunner::new_stub_echo());
    for i in 0..n {
        r.registry_for_tests()
            .begin(&format!("t{i}"), Some("conv"), TaskState::Working);
    }
    r
}

async fn list(r: &Arc<TaskRunner>, params: Value) -> Value {
    TasksListHandler::new(r.clone())
        .handle(Some(params), &ctx(WireVersion::V1))
        .await
        .unwrap()
}

fn ids(v: &Value) -> Vec<String> {
    v["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn legacy_callers_still_get_an_empty_array() {
    let r = runner_with(3);
    let out = TasksListHandler::new(r)
        .handle(None, &ctx(WireVersion::Legacy))
        .await
        .unwrap();
    assert_eq!(out, json!([]));
}

#[tokio::test]
async fn v1_returns_full_tasks_newest_first_with_all_required_fields() {
    let r = runner_with(3);
    let out = TasksListHandler::new(r)
        .handle(None, &ctx(WireVersion::V1))
        .await
        .unwrap();
    assert_eq!(ids(&out), ["t2", "t1", "t0"]);
    assert_eq!(out["tasks"][0]["contextId"], "conv");
    assert_eq!(out["tasks"][0]["status"]["state"], "TASK_STATE_WORKING");
    assert_eq!(out["nextPageToken"], "");
    assert_eq!(out["pageSize"], DEFAULT_PAGE_SIZE);
    assert_eq!(out["totalSize"], 3);
}

#[tokio::test]
async fn pages_follow_the_token_to_the_end() {
    let r = runner_with(5);
    let p1 = list(&r, json!({ "pageSize": 2 })).await;
    assert_eq!(ids(&p1), ["t4", "t3"]);
    assert_eq!(p1["totalSize"], 5);
    let p2 = list(
        &r,
        json!({ "pageSize": 2, "pageToken": p1["nextPageToken"] }),
    )
    .await;
    assert_eq!(ids(&p2), ["t2", "t1"]);
    let p3 = list(
        &r,
        json!({ "pageSize": 2, "pageToken": p2["nextPageToken"] }),
    )
    .await;
    assert_eq!(ids(&p3), ["t0"]);
    assert_eq!(p3["nextPageToken"], "", "the last page has no token");
}

#[tokio::test]
async fn an_exact_final_page_has_no_token() {
    let r = runner_with(2);
    let out = list(&r, json!({ "pageSize": 2 })).await;
    assert_eq!(ids(&out), ["t1", "t0"]);
    assert_eq!(out["nextPageToken"], "");
}

#[tokio::test]
async fn the_token_survives_new_tasks_and_state_changes() {
    let r = runner_with(4);
    let p1 = list(&r, json!({ "pageSize": 2 })).await;
    let reg = r.registry_for_tests();
    reg.begin("t-new", None, TaskState::Working);
    reg.transition("t3", TaskState::Completed);
    let p2 = list(
        &r,
        json!({ "pageSize": 2, "pageToken": p1["nextPageToken"] }),
    )
    .await;
    assert_eq!(ids(&p2), ["t1", "t0"], "an id cursor does not shift");
}

#[tokio::test]
async fn filters_by_status_context_and_timestamp() {
    let r = runner_with(3);
    let reg = r.registry_for_tests();
    reg.begin("other", Some("elsewhere"), TaskState::Working);
    reg.transition("t1", TaskState::InputRequired);

    let parked = list(&r, json!({ "status": "TASK_STATE_INPUT_REQUIRED" })).await;
    assert_eq!(ids(&parked), ["t1"]);
    assert_eq!(parked["totalSize"], 1);

    let conv = list(&r, json!({ "contextId": "elsewhere" })).await;
    assert_eq!(ids(&conv), ["other"]);

    let future = list(
        &r,
        json!({ "statusTimestampAfter": "2999-01-01T00:00:00Z" }),
    )
    .await;
    assert!(ids(&future).is_empty());
    assert_eq!(future["totalSize"], 0);
}

#[tokio::test]
async fn bad_page_size_and_token_are_invalid_params() {
    let r = runner_with(1);
    let h = TasksListHandler::new(r);
    for params in [
        json!({ "pageSize": 0 }),
        json!({ "pageSize": MAX_PAGE_SIZE + 1 }),
        json!({ "pageToken": "not-a-known-task" }),
    ] {
        let err = h
            .handle(Some(params.clone()), &ctx(WireVersion::V1))
            .await
            .unwrap_err();
        assert!(matches!(err, HandlerError::InvalidParams(_)), "{params}");
    }
}

#[tokio::test]
async fn v1_list_returns_full_tasks_with_history_and_artifacts_on_request() {
    let r = Arc::new(TaskRunner::new_stub_echo());
    let spec = crate::task_runner::TaskSpec {
        cwd: None,
        input: mur_common::a2a::Message {
            role: "user".into(),
            parts: vec![mur_common::a2a::MessagePart::Text { text: "hi".into() }],
        },
        context_task_id: None,
        task_id: Some("t-run".into()),
        intent: crate::llm::RequestIntent::Interactive,
        output_artifact_path: None,
        active_fleet: None,
        active_team: None,
        attended: false,
        deadline_secs: None,
        tool_allowlist: None,
        consult_scope: None,
        channel: None,
        session_override: None,
    };
    let _ = r.run_sync(spec).await;
    let plain = list(&r, json!({})).await;
    let t = &plain["tasks"][0];
    assert_eq!(t["history"][0]["parts"][0]["text"], "hi", "{t}");
    assert!(
        t.get("artifacts").is_none(),
        "includeArtifacts defaults off"
    );
    let full = list(&r, json!({ "includeArtifacts": true, "historyLength": 1 })).await;
    let t = &full["tasks"][0];
    assert_eq!(t["artifacts"][0]["artifactId"], "t-run-reply", "{t}");
    assert_eq!(t["history"].as_array().unwrap().len(), 1);
}
