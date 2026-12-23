//! Task handles outside the turn itself: starting an async task, cancelling
//! one, and reading back its state, usage and registry record.

use super::*;

impl TaskRunner {
    pub fn start_async(&self, spec: TaskSpec) -> AsyncTaskHandle {
        // Drain guard: reject new tasks when the runtime is draining for restart.
        // Must run BEFORE the task is registered as Working so await_idle is never blocked
        // by a phantom Working entry.
        if self.draining.load(Ordering::SeqCst) {
            tracing::debug!(
                "start_async called while draining — returning transient failure without registering a Working entry"
            );
            let id = format!("task-{}", Uuid::now_v7());
            let now = chrono::Utc::now().to_rfc3339();
            let (tx_done, rx_done) = oneshot::channel::<TaskOutcome>();
            let _ = tx_done.send(TaskOutcome::Failed(Task {
                id: id.clone(),
                state: TaskState::Failed,
                messages: vec![spec.input],
                created_at: now.clone(),
                completed_at: Some(now),
                error: Some(task_error(
                    "draining",
                    "agent is draining for restart; retry shortly".into(),
                    true,
                )),
                usage: None,
                artifacts: None,
            }));
            return AsyncTaskHandle { id, done: rx_done };
        }
        self.last_activity_at
            .store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
        let id = format!("task-{}", Uuid::now_v7());
        let (tx_done, rx_done) = oneshot::channel::<TaskOutcome>();
        let (tx_cancel, mut rx_cancel) = oneshot::channel::<()>();
        self.cancel_signals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone(), tx_cancel);
        self.registry
            .begin(&id, spec.context_task_id.as_deref(), TaskState::Working);
        let id_clone = id.clone();
        let registry = self.registry.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {
                    let reply = echo_response(&spec.input);
                    registry.transition(&id_clone, TaskState::Completed);
                    let _ = tx_done.send(TaskOutcome::Completed(Task {
                        id: id_clone.clone(),
                        state: TaskState::Completed,
                        messages: vec![spec.input, reply],
                artifacts: None,
                        created_at: chrono::Utc::now().to_rfc3339(),
                        completed_at: Some(chrono::Utc::now().to_rfc3339()),
                        error: None,
                        usage: None,
                    }));
                }
                _ = &mut rx_cancel => {
                    registry.transition(&id_clone, TaskState::Cancelled);
                    let _ = tx_done.send(TaskOutcome::Cancelled(Task {
                        id: id_clone.clone(),
                        state: TaskState::Cancelled,
                artifacts: None,
                        messages: vec![spec.input],
                        created_at: chrono::Utc::now().to_rfc3339(),
                        completed_at: Some(chrono::Utc::now().to_rfc3339()),
                        error: None,
                        usage: None,
                    }));
                }
            }
        });
        AsyncTaskHandle { id, done: rx_done }
    }

    pub async fn cancel(&self, task_id: &str) -> Result<(), String> {
        let tx = self
            .cancel_signals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(task_id);
        // Whether or not the generation is still cancellable, the task's
        // jobs are (D3): a cancel means "stop everything this task started".
        self.kill_jobs_of(task_id).await;
        match tx {
            Some(tx) => {
                let _ = tx.send(());
                Ok(())
            }
            None => Err(format!("task {task_id} not cancellable")),
        }
    }

    pub(super) fn set_state(&self, id: &str, state: TaskState) {
        self.registry.transition(id, state);
    }

    /// The final `Task.usage` of a recent turn, for `tasks/get` (#2083).
    pub fn get_usage(&self, id: &str) -> Option<serde_json::Value> {
        self.task_usage.get(id)
    }

    pub fn get_state(&self, id: &str) -> Option<TaskState> {
        self.registry.get(id).map(|r| r.state)
    }

    /// The whole registry record of a recent task: state, `contextId` and
    /// last-change time, for the A2A v1 `Task` shape.
    pub fn get_record(&self, id: &str) -> Option<TaskRecord> {
        self.registry.get(id)
    }

    /// Every recent task with its record, newest first, for `ListTasks`.
    pub fn list_records(&self) -> Vec<(String, TaskRecord)> {
        self.registry.snapshot()
    }

    #[cfg(test)]
    pub(crate) fn registry_for_tests(&self) -> &TaskRegistry {
        &self.registry
    }

    /// The sink a running turn's approval prompts and step frames go to.
    #[cfg(test)]
    pub(crate) async fn client_notifier_for_tests(
        &self,
        id: &str,
    ) -> Option<tokio::sync::mpsc::Sender<serde_json::Value>> {
        self.client_notifiers
            .lock()
            .await
            .get(id)
            .map(|(tx, _)| tx.clone())
    }

    /// Unix timestamp of the last inbound task (`run_sync`/`start_async`).
    /// Returns 0 if no task has been handled yet.
    pub fn last_activity_at(&self) -> i64 {
        self.last_activity_at.load(Ordering::Relaxed)
    }
}
