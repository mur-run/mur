use super::*;
use crate::llm::RequestIntent;
use crate::task_runner::TaskSpec;
use mur_common::a2a::{Message, MessagePart};

fn spec(task_id: &str, context: &str) -> TaskSpec {
    TaskSpec {
        cwd: None,
        input: Message {
            role: "user".into(),
            parts: vec![MessagePart::Text { text: "hi".into() }],
        },
        context_task_id: Some(context.into()),
        task_id: Some(task_id.into()),
        intent: RequestIntent::Interactive,
        output_artifact_path: None,
        active_fleet: None,
        active_team: None,
        attended: false,
        deadline_secs: None,
        tool_allowlist: None,
        consult_scope: None,
        channel: None,
        session_override: None,
    }
}

fn ctx(wire: WireVersion) -> RequestContext {
    RequestContext {
        wire,
        ..RequestContext::owner()
    }
}

#[tokio::test]
async fn the_same_task_answers_in_the_shape_its_caller_declared() {
    let runner = Arc::new(TaskRunner::new_stub_echo());
    let _ = runner.run_sync(spec("t-wire", "ctx-wire")).await;
    let h = TasksGetHandler::new(runner);
    let params = || Some(json!({ "id": "t-wire" }));

    let legacy = h.handle(params(), &ctx(WireVersion::Legacy)).await.unwrap();
    assert_eq!(legacy["id"], "t-wire");
    assert_eq!(legacy["state"], "completed");
    assert!(legacy.get("status").is_none());
    assert!(legacy.get("contextId").is_none());

    let v1 = h.handle(params(), &ctx(WireVersion::V1)).await.unwrap();
    assert_eq!(v1["id"], "t-wire");
    assert_eq!(v1["contextId"], "ctx-wire");
    assert_eq!(v1["status"]["state"], "TASK_STATE_COMPLETED");
    assert!(v1["status"]["timestamp"].as_str().unwrap().ends_with('Z'));
    assert!(v1.get("state").is_none());
    assert!(v1.get("usage").is_none(), "v1 carries usage under metadata");
    if let Some(usage) = legacy.get("usage") {
        assert_eq!(&v1["metadata"]["usage"], usage);
    }
}

#[tokio::test]
async fn an_unknown_task_is_not_found_on_both_wires() {
    let h = TasksGetHandler::new(Arc::new(TaskRunner::new_stub_echo()));
    for wire in [WireVersion::Legacy, WireVersion::V1] {
        let err = h
            .handle(Some(json!({ "id": "nope" })), &ctx(wire))
            .await
            .unwrap_err();
        assert!(matches!(err, HandlerError::TaskNotFound(id) if id == "nope"));
    }
}
