//! An attended turn whose approval is waiting must not leave the call listed
//! in `hitl/pending` for the full background wait once nobody is there.
//! Cancelling (Esc×2 in murmur sends `tasks/cancel`) ends the turn; a client
//! that just disconnects moves it to the background with a short cap
//! (`DISCONNECTED_PARK_MAX`). Four calls were once found still listed an hour
//! after their turns were abandoned, due to expire a week later.

use super::*;
use crate::protocol::a2a_server::{MethodHandler, RequestContext};
use crate::protocol::methods::message_send::MessageSendHandler;
use std::time::Duration;

/// A runner whose one `bash date` call needs approval, answered by nobody.
fn runner(calls: Arc<AtomicU64>) -> Arc<TaskRunner> {
    use crate::llm::stub::SequenceLlm;
    let responses = vec![
        tool_call_response("c-1", "date"),
        end_turn_response("SHOULD NOT REACH"),
    ];
    Arc::new(
        TaskRunner::with_llm(Arc::new(SequenceLlm::new(responses)))
            .with_tools(vec![Arc::new(CountingBashTool {
                calls,
                seen_task: Default::default(),
            })])
            .with_tools_policy(vec![])
            .with_pending_approvals(empty_pending_approvals())
            .with_sandbox_enforcing(true)
            .with_hitl_timeout_secs(1)
            .with_iteration_ceiling(3),
    )
}

/// Start an attended turn on a connection; the returned receiver is the
/// connection's read side — drop it and the client is gone.
fn start(
    runner: &Arc<TaskRunner>,
    task_id: &str,
) -> (
    tokio::task::JoinHandle<Result<serde_json::Value, crate::protocol::a2a_server::HandlerError>>,
    tokio::sync::mpsc::Receiver<serde_json::Value>,
) {
    let handler = MessageSendHandler::new(runner.clone());
    let (ntx, nrx) = tokio::sync::mpsc::channel::<serde_json::Value>(256);
    let p = serde_json::json!({
        "task_id": task_id,
        "message": { "role": "user", "parts": [{ "kind": "text", "text": "run date" }] }
    });
    let turn = tokio::spawn(async move {
        handler
            .handle(Some(p), &RequestContext::with_notifier(ntx))
            .await
    });
    (turn, nrx)
}

/// Keep reading the connection, as murmur does.
fn drain(mut nrx: tokio::sync::mpsc::Receiver<serde_json::Value>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move { while nrx.recv().await.is_some() {} })
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..500 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what}");
}

#[tokio::test]
async fn cancelling_a_turn_with_a_parked_approval_unlists_it() {
    let calls = Arc::new(AtomicU64::new(0));
    let runner = runner(calls.clone());
    let parking = runner.parking();
    let (turn, nrx) = start(&runner, "t-esc");
    let _reader = drain(nrx);

    // The attended card times out and the call parks, as in the field.
    until("the unanswered call never parked", || {
        !parking.list().is_empty()
    })
    .await;

    runner.cancel("t-esc").await.expect("cancel");
    let _ = tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("a cancelled turn must end promptly");

    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "never approved, never ran"
    );
    assert!(
        parking.list().is_empty(),
        "a cancelled turn's call stays in hitl/pending: {:?}",
        parking.list()
    );
}

/// Parked first (#2770), then the client leaves: the call stays answerable
/// from `hitl/pending`, but only until the disconnect cap, not for a week.
#[tokio::test]
async fn a_dropped_connection_caps_an_already_parked_approval() {
    let calls = Arc::new(AtomicU64::new(0));
    let runner = runner(calls.clone());
    let parking = runner.parking();
    let cap = Duration::from_millis(1500);
    parking.set_disconnect_park_max(cap);
    let (turn, nrx) = start(&runner, "t-gone");
    let reader = drain(nrx);
    until("the unanswered call never parked", || {
        !parking.list().is_empty()
    })
    .await;

    reader.abort(); // the client quits without tasks/cancel
    until(
        "a gone client's turn was never moved to the background",
        || parking.disconnect_cap("t-gone").is_some(),
    )
    .await;
    let listed = parking.list();
    assert_eq!(
        listed.len(),
        1,
        "still answerable after the client left: {listed:?}"
    );
    let latest = chrono::Utc::now() + chrono::Duration::from_std(cap).unwrap();
    assert!(
        listed[0].expires_at <= latest,
        "listed past the disconnect cap: {:?}",
        listed[0].expires_at
    );

    let _ = tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("the turn ends at the disconnect cap, not a week later");
    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "never approved, never ran"
    );
    assert!(
        parking.list().is_empty(),
        "a gone client's call outlived its turn: {:?}",
        parking.list()
    );
}

/// The client leaves while the card is still up: the call parks at once,
/// with the short cap, instead of timing out into the week-long park.
#[tokio::test]
async fn a_dropped_connection_before_the_timeout_parks_with_the_cap() {
    let calls = Arc::new(AtomicU64::new(0));
    let runner = runner(calls.clone());
    let parking = runner.parking();
    parking.set_disconnect_park_max(Duration::from_secs(60));
    let (turn, mut nrx) = start(&runner, "t-early");
    // Wait for the prompt, then hang up before the 1 s timeout.
    loop {
        let f = tokio::time::timeout(Duration::from_secs(5), nrx.recv())
            .await
            .expect("a prompt")
            .expect("open");
        if f["method"] == "tool/approval_needed" {
            break;
        }
    }
    drop(nrx);
    until("the call never parked after the client left", || {
        !parking.list().is_empty()
    })
    .await;
    let listed = parking.list();
    let latest = chrono::Utc::now() + chrono::Duration::seconds(60);
    assert!(
        listed[0].expires_at <= latest,
        "parked for the full background wait: {:?}",
        listed[0].expires_at
    );
    // Not decided by anyone: the turn is still waiting, nothing ran.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !turn.is_finished(),
        "the call must wait for a human, not time out"
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    runner.cancel("t-early").await.expect("cancel");
    let _ = tokio::time::timeout(Duration::from_secs(5), turn).await;
}
