//! #3116: a request holds its task id for as long as anything keyed by it is
//! registered, not only while the turn itself runs. The turn holds the id too
//! (`run_recorded`), so these stop the request before its turn has begun.

use super::*;
use crate::protocol::a2a_server::{MethodHandler, RequestContext};
use crate::protocol::methods::channel_delegate::ChannelDelegateHandler;
use crate::protocol::methods::message_send::MessageSendHandler;
use std::time::Duration;

const ID: &str = "live";

async fn holds_its_id_before_the_turn_begins(
    runner: Arc<TaskRunner>,
    handler: impl MethodHandler + 'static,
) {
    // Every request registers an approval sink before its turn, so this stops
    // it there.
    let sinks = runner.approval_sinks.lock().await;
    let request = tokio::spawn(async move {
        let params = serde_json::json!({
            "message": { "role": "user", "parts": [{ "kind": "text", "text": "hi" }] },
            "task_id": ID,
            "channel_id": "fleet-nope",
        });
        handler.handle(Some(params), &RequestContext::none()).await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while runner.claim_task_id(ID).is_ok() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the request holds its id while it registers its routes");
    assert!(runner.get_state(ID).is_none(), "the turn has not begun");

    drop(sinks);
    let task = request.await.unwrap().expect("the turn runs");
    assert_eq!(task["state"], "completed", "{task}");
    assert!(
        runner.claim_task_id(ID).is_ok(),
        "released once it returned"
    );
}

#[tokio::test]
async fn message_send_holds_its_id_before_the_turn_begins() {
    let runner = Arc::new(TaskRunner::new_stub_echo());
    let (tx, _rx) = tokio::sync::mpsc::channel(64);
    let handler = MessageSendHandler::new(runner.clone()).with_streaming(tx);
    holds_its_id_before_the_turn_begins(runner, handler).await;
}

#[tokio::test]
async fn channel_delegate_holds_its_id_before_the_turn_begins() {
    let home = tempfile::TempDir::new().unwrap();
    let runner = Arc::new(TaskRunner::new_stub_echo());
    let handler = ChannelDelegateHandler::new(
        runner.clone(),
        Arc::new(mur_common::identity::AgentIdentity::generate()),
        "specialist".into(),
        1,
        home.path().to_path_buf(),
    );
    holds_its_id_before_the_turn_begins(runner, handler).await;
}
