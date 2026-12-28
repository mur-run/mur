//! A task's state and usage are read as one: an id reused by turn after turn
//! never answers with one turn's state and another's usage, or an ended turn
//! with none.

use super::*;
use crate::protocol::a2a_server::{MethodHandler, RequestContext};
use crate::protocol::methods::tasks::{TasksGetHandler, TasksListHandler};
use mur_common::WireVersion;
use serde_json::{Value, json};
use std::sync::atomic::AtomicBool;

const ID: &str = "reused";
/// Enough reads that reading the two apart is caught on every run.
const READS: usize = 20_000;

/// Stops the writer when dropped, so a failed assertion ends the test too.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Reuse `ID` for one turn after another until stopped. Turn `n` has context
/// `n` and spends `n` tokens, so a mixed answer shows.
fn reuse_id(runner: Arc<TaskRunner>) -> StopOnDrop {
    let turn = |r: &TaskRunner, n: u64| {
        let ctx = n.to_string();
        r.registry.begin(ID, Some(&ctx), TaskState::Working);
        r.registry.usage.insert(ID, json!({ "input_tokens": n }));
        r.registry.transition(ID, TaskState::Completed);
    };
    turn(&runner, 0);
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    std::thread::spawn(move || {
        let mut n = 1;
        while !stopped.load(Ordering::Relaxed) {
            turn(&runner, n);
            n += 1;
        }
    });
    StopOnDrop(stop)
}

fn ctx(wire: WireVersion) -> RequestContext {
    RequestContext {
        wire,
        ..RequestContext::owner()
    }
}

fn assert_one_turn(task: &Value) {
    let usage = &task["metadata"]["usage"];
    if task["status"]["state"] == "TASK_STATE_COMPLETED" {
        assert!(usage.is_object(), "ended without usage: {task}");
    }
    if usage.is_object() {
        let spent = usage["input_tokens"].to_string();
        assert_eq!(task["contextId"], spent, "another turn's usage: {task}");
    }
}

#[tokio::test]
async fn get_task_answers_with_the_state_and_usage_of_one_turn() {
    let runner = Arc::new(TaskRunner::new_stub_echo());
    let _writer = reuse_id(runner.clone());
    let h = TasksGetHandler::new(runner);
    for _ in 0..READS {
        let p = Some(json!({ "id": ID }));
        assert_one_turn(&h.handle(p, &ctx(WireVersion::V1)).await.unwrap());
    }
}

#[tokio::test]
async fn a_legacy_get_never_shows_an_ended_turn_without_usage() {
    let runner = Arc::new(TaskRunner::new_stub_echo());
    let _writer = reuse_id(runner.clone());
    let h = TasksGetHandler::new(runner);
    for _ in 0..READS {
        let p = Some(json!({ "id": ID }));
        let task = h.handle(p, &ctx(WireVersion::Legacy)).await.unwrap();
        if task["state"] == "completed" {
            assert!(task["usage"].is_object(), "ended without usage: {task}");
        }
    }
}

#[tokio::test]
async fn list_tasks_answers_with_the_state_and_usage_of_one_turn() {
    let runner = Arc::new(TaskRunner::new_stub_echo());
    let _writer = reuse_id(runner.clone());
    let h = TasksListHandler::new(runner);
    for _ in 0..READS {
        let page = h.handle(None, &ctx(WireVersion::V1)).await.unwrap();
        assert_one_turn(&page["tasks"][0]);
    }
}
