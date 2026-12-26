//! #3116: a request that names the task id of a turn still running is refused
//! before it touches anything of that turn's.

use super::channel_delegate::ChannelDelegateHandler;
use super::message_send::MessageSendHandler;
use super::stream_v1::SendStreamingMessageHandler;
use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};
use crate::task_runner::{TaskRunner, TaskSpec};
use mur_common::WireVersion;
use mur_common::a2a::TaskState;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;

const ID: &str = "live";
const TASK_ID_IN_USE: i32 = -32031;
/// Far below the slow stub's sleep, so a duplicate that ran is a failure.
const PATIENCE: Duration = Duration::from_secs(5);

fn params() -> Value {
    json!({
        "message": { "role": "user", "parts": [{ "kind": "text", "text": "hi" }] },
        "task_id": ID,
        "channel_id": "fleet-nope",
    })
}

fn send_handler(runner: &Arc<TaskRunner>) -> MessageSendHandler {
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    MessageSendHandler::new(runner.clone()).with_streaming(tx)
}

fn delegate_handler(runner: &Arc<TaskRunner>, home: &std::path::Path) -> ChannelDelegateHandler {
    ChannelDelegateHandler::new(
        runner.clone(),
        Arc::new(mur_common::identity::AgentIdentity::generate()),
        "specialist".into(),
        1,
        home.to_path_buf(),
    )
}

async fn until_working(runner: &TaskRunner, id: &str) {
    tokio::time::timeout(PATIENCE, async {
        while runner.get_state(id) != Some(TaskState::Working) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the turn starts");
}

/// A turn under [`ID`] that is running, with its client's routes in place.
async fn running(runner: &Arc<TaskRunner>) -> JoinHandle<Result<Value, HandlerError>> {
    let h = send_handler(runner);
    let turn = tokio::spawn(async move { h.handle(Some(params()), &RequestContext::none()).await });
    until_working(runner, ID).await;
    turn
}

async fn refused(h: &dyn MethodHandler) {
    refused_over(h, &RequestContext::none()).await;
}

async fn refused_over(h: &dyn MethodHandler, ctx: &RequestContext) {
    let err = tokio::time::timeout(PATIENCE, h.handle(Some(params()), ctx))
        .await
        .expect("a duplicate is refused, not run")
        .expect_err("a duplicate is refused, not answered with a task");
    assert_eq!(err.code(WireVersion::Legacy), TASK_ID_IN_USE, "{err}");
    assert_eq!(err.code(WireVersion::V1), TASK_ID_IN_USE, "{err}");
    assert!(err.to_string().contains(ID), "names the id: {err}");
    let data = err.data(WireVersion::V1).expect("v1 errors carry a reason");
    assert_eq!(data[0]["reason"], "TASK_ID_IN_USE");
}

/// The running turn still has its record, its steering, its client's approval
/// sink and its cancel signal.
async fn untouched(runner: &TaskRunner) {
    assert_eq!(runner.get_state(ID), Some(TaskState::Working));
    runner
        .inject_steering(ID, "still there?".into())
        .await
        .expect("steering still reaches the running turn");
    runner
        .set_turn_background(ID, false)
        .await
        .expect("the running turn still has its approval sink");
}

async fn cancelled(runner: &TaskRunner, turn: JoinHandle<Result<Value, HandlerError>>) {
    runner
        .cancel(ID)
        .await
        .expect("the running turn can still be cancelled");
    let task = tokio::time::timeout(PATIENCE, turn)
        .await
        .expect("the cancel reached the turn that was running")
        .unwrap()
        .expect("a task");
    assert_eq!(task["state"], "cancelled", "{task}");
}

#[tokio::test]
async fn message_send_refuses_a_running_turns_id_and_leaves_that_turn_alone() {
    let runner = Arc::new(TaskRunner::new_stub_slow());
    let turn = running(&runner).await;
    refused(&send_handler(&runner)).await;
    untouched(&runner).await;
    cancelled(&runner, turn).await;
}

#[tokio::test]
async fn channel_delegate_refuses_a_running_turns_id_and_leaves_that_turn_alone() {
    let home = tempfile::TempDir::new().unwrap();
    let runner = Arc::new(TaskRunner::new_stub_slow());
    let turn = running(&runner).await;
    refused(&delegate_handler(&runner, home.path())).await;
    untouched(&runner).await;
    cancelled(&runner, turn).await;
}

/// The duplicate's stream is not opened either: a v1 client that got a `task`
/// frame would take the running turn's id for its own.
#[tokio::test]
async fn a_v1_stream_refuses_a_running_turns_id_and_leaves_that_turn_alone() {
    let runner = Arc::new(TaskRunner::new_stub_slow());
    let turn = running(&runner).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let ctx = RequestContext {
        notifier: Some(tx),
        wire: WireVersion::V1,
        request_id: Some(json!(7)),
        ..RequestContext::none()
    };
    let stream = SendStreamingMessageHandler::new(MessageSendHandler::new(runner.clone()));
    refused_over(&stream, &ctx).await;
    assert!(rx.try_recv().is_err(), "no frame was sent");
    untouched(&runner).await;
    cancelled(&runner, turn).await;
}

/// A v1 reply reads the ended turn's state and spend by its id, so the id must
/// outlast the turn until that reply is built.
#[tokio::test]
async fn an_ended_turn_holds_its_id_until_its_reply_is_built() {
    let runner = Arc::new(TaskRunner::new_stub_echo());
    let h = send_handler(&runner);
    let ctx = RequestContext::none();
    let turn = h.run_turn(params(), &ctx, None).await.expect("runs");
    assert!(runner.claim_task_id(ID).is_err(), "still held");
    drop(turn);
    assert!(runner.claim_task_id(ID).is_ok(), "released with the turn");
}

/// Draining is when a running turn is being waited for, and the drain refusal
/// used to drop its routes all the same. The id is checked first now, so the
/// drain check is never reached; this guards that order.
#[tokio::test]
async fn a_duplicate_while_draining_leaves_the_running_turn_alone() {
    let runner = Arc::new(TaskRunner::new_stub_slow());
    let turn = running(&runner).await;
    runner.begin_drain();
    refused(&send_handler(&runner)).await;
    untouched(&runner).await;
    cancelled(&runner, turn).await;
}

/// A turn the runtime started itself has an id too, which `tasks/list` shows.
#[tokio::test]
async fn the_id_of_a_turn_the_runtime_started_is_refused_too() {
    let runner = Arc::new(TaskRunner::new_stub_slow());
    let r = runner.clone();
    let spec = TaskSpec {
        input: serde_json::from_value(params()["message"].clone()).unwrap(),
        context_task_id: None,
        task_id: None,
        active_fleet: None,
        active_team: None,
        intent: crate::llm::RequestIntent::Interactive,
        output_artifact_path: None,
        cwd: None,
        attended: false,
        deadline_secs: None,
        tool_allowlist: None,
        consult_scope: None,
        channel: None,
        session_override: None,
    };
    let turn = tokio::spawn(async move { r.run_sync(spec).await });
    let id = tokio::time::timeout(PATIENCE, async {
        loop {
            if let Some(crate::task_runner::ListedTask { id, .. }) = runner.list_records().first() {
                break id.clone();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the scheduled turn starts");
    let mut p = params();
    p["task_id"] = json!(id);
    let ctx = RequestContext::none();
    let out = tokio::time::timeout(PATIENCE, send_handler(&runner).handle(Some(p), &ctx))
        .await
        .expect("refused, not run");
    assert_eq!(
        out.expect_err("refused").code(WireVersion::Legacy),
        TASK_ID_IN_USE
    );
    turn.abort();
}

#[tokio::test]
async fn an_ended_turns_id_can_be_used_again() {
    let home = tempfile::TempDir::new().unwrap();
    let runner = Arc::new(TaskRunner::new_stub_echo());
    let ctx = RequestContext::none();
    for _ in 0..2 {
        let send = send_handler(&runner).handle(Some(params()), &ctx).await;
        assert_eq!(send.expect("runs")["state"], "completed");
        let delegate = delegate_handler(&runner, home.path())
            .handle(Some(params()), &ctx)
            .await;
        assert_eq!(delegate.expect("runs")["state"], "completed");
    }
}

/// A turn whose call was dropped mid-way must not hold its id for good.
#[tokio::test]
async fn a_dropped_turn_gives_its_id_back() {
    let runner = Arc::new(TaskRunner::new_stub_slow());
    let dropped = running(&runner).await;
    dropped.abort();
    let _ = dropped.await;
    let again = running(&runner).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!again.is_finished(), "accepted and running");
    cancelled(&runner, again).await;
}
