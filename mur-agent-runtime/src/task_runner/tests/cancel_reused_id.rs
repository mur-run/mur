//! `CancelTask` answers about the turn it cancelled. An id is free again as
//! soon as its turn ends, so the next turn may take it before the reply is
//! built, and that one is still running.

use super::*;
use crate::protocol::a2a_server::{MethodHandler, RequestContext};
use crate::protocol::methods::tasks::TasksCancelHandler;
use mur_common::WireVersion;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::atomic::AtomicBool;

const ID: &str = "reused";
/// Enough cancels that answering about the next turn is caught on every run.
const CANCELS: usize = 50_000;

fn v1() -> RequestContext {
    RequestContext {
        wire: WireVersion::V1,
        ..RequestContext::owner()
    }
}

/// Start turn `n` under [`ID`] in the order `run_sync` does. Its context is `n`.
fn start(r: &TaskRunner, n: u64) -> oneshot::Receiver<()> {
    r.registry
        .begin(ID, Some(&n.to_string()), TaskState::Working);
    let (tx, rx) = oneshot::channel();
    r.cancel_signals.lock().unwrap().insert(ID.into(), tx);
    rx
}

/// End turn `n` in the order `run_sync` does. It spent `n` tokens. Returns
/// whether a cancel had taken its signal.
fn end(r: &TaskRunner, n: u64) -> bool {
    let cancelled = r.take_cancel_signal(ID).is_none();
    r.registry.usage.insert(ID, json!({ "input_tokens": n }));
    r.registry.transition(
        ID,
        if cancelled {
            TaskState::Cancelled
        } else {
            TaskState::Completed
        },
    );
    cancelled
}

#[tokio::test]
async fn cancel_task_never_answers_about_a_turn_it_did_not_cancel() {
    let runner = Arc::new(TaskRunner::new_stub_echo());
    let stop = Arc::new(AtomicBool::new(false));
    let writer = std::thread::spawn({
        let (runner, stop) = (runner.clone(), stop.clone());
        move || {
            let mut cancelled = HashSet::new();
            let mut n = 0;
            while !stop.load(Ordering::Relaxed) {
                let _signal = start(&runner, n);
                if end(&runner, n) {
                    cancelled.insert(n.to_string());
                }
                n += 1;
            }
            cancelled
        }
    });
    let h = TasksCancelHandler::new(runner);
    let mut replies: Vec<Value> = Vec::new();
    for _ in 0..CANCELS {
        // An error is a turn that had already ended, or not started yet.
        if let Ok(task) = h.handle(Some(json!({ "id": ID })), &v1()).await {
            replies.push(task);
        }
    }
    stop.store(true, Ordering::Relaxed);
    let cancelled = writer.join().unwrap();

    assert!(!replies.is_empty(), "no cancel ever landed");
    for task in &replies {
        let turn = task["contextId"].as_str().unwrap();
        assert!(cancelled.contains(turn), "turn was not cancelled: {task}");
        assert_eq!(task["status"]["state"], "TASK_STATE_CANCELED", "{task}");
        let usage = &task["metadata"]["usage"];
        if usage.is_object() {
            let spent = usage["input_tokens"].to_string();
            assert_eq!(turn, spent, "another turn's usage: {task}");
        }
    }
}
