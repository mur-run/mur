//! The messages and artifacts of recent tasks, keyed by task id.
//!
//! The task registry holds state, context and timestamps only; an A2A v1
//! `Task` also carries `history` and `artifacts`. This store keeps, per task,
//! the legacy `Task` the turn produced: just the input while it runs, the
//! whole result once it ends. Same cap and lifetime as the registry (in
//! memory, lost on restart, oldest evicted first).

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use mur_common::a2a::{Task, TaskState};

use super::{TaskOutcome, TaskRunner, TaskSpec};

const MAX_ENTRIES: usize = super::MAX_REGISTRY_ENTRIES;

#[derive(Debug, Default)]
pub(crate) struct TaskContentsStore {
    inner: Mutex<Store>,
}

#[derive(Debug, Default)]
struct Store {
    by_id: HashMap<String, Task>,
    /// Insertion order, oldest first, for eviction.
    order: VecDeque<String>,
}

impl TaskContentsStore {
    fn lock(&self) -> std::sync::MutexGuard<'_, Store> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record (or replace) what `task.id` holds.
    pub(crate) fn put(&self, task: Task) {
        let mut s = self.lock();
        let id = task.id.clone();
        if s.by_id.insert(id.clone(), task).is_none() {
            s.order.push_back(id);
            while s.order.len() > MAX_ENTRIES {
                if let Some(oldest) = s.order.pop_front() {
                    s.by_id.remove(&oldest);
                }
            }
        }
    }

    pub(crate) fn get(&self, id: &str) -> Option<Task> {
        self.lock().by_id.get(id).cloned()
    }
}

impl TaskOutcome {
    /// The task this outcome carries, whatever the ending.
    pub fn task(&self) -> &Task {
        match self {
            Self::Completed(t) | Self::Failed(t) | Self::Cancelled(t) => t,
        }
    }
}

impl TaskRunner {
    /// One synchronous turn with its contents recorded: the input as soon as
    /// the turn starts (so a v1 `Task` of a running turn has its history),
    /// the result once it ends. The id is minted here when the caller sent
    /// none, in the same shape `run_sync_inner` would use.
    pub(super) async fn run_recorded(
        &self,
        mut spec: TaskSpec,
        sink: Option<tokio::sync::mpsc::Sender<crate::llm::StreamDelta>>,
        steer_rx: Option<tokio::sync::mpsc::Receiver<String>>,
    ) -> TaskOutcome {
        let id = spec
            .task_id
            .get_or_insert_with(|| format!("task-{}", uuid::Uuid::now_v7()))
            .clone();
        let now = chrono::Utc::now().to_rfc3339();
        self.task_contents.put(Task {
            id,
            state: TaskState::Working,
            messages: vec![spec.input.clone()],
            created_at: now,
            completed_at: None,
            error: None,
            usage: None,
            artifacts: None,
        });
        let outcome = self.run_sync_inner(spec, sink, steer_rx).await;
        self.task_contents.put(outcome.task().clone());
        outcome
    }

    /// The recorded contents of a recent task, for the v1 `Task` shape.
    pub fn get_contents(&self, id: &str) -> Option<Task> {
        self.task_contents.get(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str) -> Task {
        Task {
            id: id.into(),
            state: TaskState::Working,
            messages: vec![],
            created_at: String::new(),
            completed_at: None,
            error: None,
            usage: None,
            artifacts: None,
        }
    }

    #[test]
    fn keeps_the_latest_and_evicts_the_oldest_past_the_cap() {
        let s = TaskContentsStore::default();
        s.put(task("t0"));
        let mut done = task("t0");
        done.state = TaskState::Completed;
        s.put(done);
        assert_eq!(s.get("t0").unwrap().state, TaskState::Completed);
        for i in 1..=MAX_ENTRIES {
            s.put(task(&format!("t{i}")));
        }
        assert!(s.get("t0").is_none(), "oldest evicted past the cap");
        assert_eq!(s.lock().order.len(), MAX_ENTRIES);
    }
}
