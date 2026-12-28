//! What a task is driven and read by, apart from the turn's own code:
//! starting an async task, cancelling one, moving its registry state, and
//! reading back its state, usage and record.

use super::*;

/// A task refused because the runtime is draining for restart. Recoverable:
/// the caller should retry once the agent is back up.
pub(super) fn draining_task(task_id: Option<String>, input: Message) -> Task {
    let now = chrono::Utc::now().to_rfc3339();
    Task {
        id: task_id.unwrap_or_else(|| format!("task-{}", Uuid::now_v7())),
        state: TaskState::Failed,
        messages: vec![input],
        created_at: now.clone(),
        completed_at: Some(now),
        error: Some(task_error(
            "draining",
            "agent is draining for restart; retry shortly".into(),
            true,
        )),
        usage: None,
        artifacts: None,
    }
}

/// Why [`TaskRunner::cancel_turn`] cancelled nothing.
#[derive(Debug)]
pub(crate) enum CancelRefusal {
    NotFound,
    /// The task's turn had already ended, in this state.
    Ended(TaskState),
    /// The turn has not ended, but has nothing left to stop.
    NotCancellable,
}

impl TaskRunner {
    pub fn start_async(&self, spec: TaskSpec) -> AsyncTaskHandle {
        // Drain guard: reject new tasks when the runtime is draining for restart.
        // Must run BEFORE the task is registered as Working so await_idle is never blocked
        // by a phantom Working entry.
        if self.draining.load(Ordering::SeqCst) {
            tracing::debug!(
                "start_async called while draining — returning transient failure without registering a Working entry"
            );
            let task = draining_task(None, spec.input);
            let id = task.id.clone();
            let (tx_done, rx_done) = oneshot::channel::<TaskOutcome>();
            let _ = tx_done.send(TaskOutcome::Refused(task));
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
        let (tx, jobs) = {
            let mut signals = self
                .cancel_signals
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            (signals.remove(task_id), self.running_jobs_of(task_id))
        };
        // Whether or not the generation is still cancellable, the task's
        // jobs are (D3): a cancel means "stop everything this task started".
        self.kill_jobs(task_id, jobs).await;
        match tx {
            Some(tx) => {
                let _ = tx.send(());
                Ok(())
            }
            None => Err(format!("task {task_id} not cancellable")),
        }
    }

    /// [`Self::cancel`] for a caller that answers with the task: the record of
    /// the turn whose signal was taken, as it was then. A turn reusing an id is
    /// recorded before its signal is added, and a signal is removed before its
    /// turn ends, so while one is in the map the record is that turn's. Lock
    /// order: `cancel_signals`, then the registry or the job table.
    pub(crate) async fn cancel_turn(&self, id: &str) -> Result<TaskRecord, CancelRefusal> {
        let (record, tx, jobs) = {
            let mut signals = self
                .cancel_signals
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let record = self.registry.get(id).ok_or(CancelRefusal::NotFound)?;
            if is_terminal_state(&record.state) {
                return Err(CancelRefusal::Ended(record.state));
            }
            (record, signals.remove(id), self.running_jobs_of(id))
        };
        // As in `cancel`: the jobs are stopped with or without a signal.
        self.kill_jobs(id, jobs).await;
        let _ = tx.ok_or(CancelRefusal::NotCancellable)?.send(());
        Ok(record)
    }

    /// The bash jobs `task_id` has running now. A cancel lists them while it
    /// holds `cancel_signals`: a turn adds its signal before it can start a
    /// job, so a later turn reusing the id has none in the list.
    fn running_jobs_of(&self, task_id: &str) -> Vec<String> {
        self.bash_jobs
            .as_ref()
            .map(|t| t.running_owned_by(task_id))
            .unwrap_or_default()
    }

    async fn kill_jobs(&self, task_id: &str, jobs: Vec<String>) {
        if let Some(t) = &self.bash_jobs {
            let n = t.kill_listed(jobs).await;
            if n > 0 {
                tracing::info!(task_id, jobs = n, "ended the task's running bash jobs");
            }
        }
    }

    pub(super) async fn kill_jobs_of(&self, task_id: &str) {
        self.kill_jobs(task_id, self.running_jobs_of(task_id)).await;
    }

    /// Take the task's cancel signal out of the map: from here on
    /// `tasks/cancel` answers "not cancellable".
    pub(super) fn take_cancel_signal(&self, id: &str) -> Option<oneshot::Sender<()>> {
        self.cancel_signals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
    }

    pub(super) fn set_state(&self, id: &str, state: TaskState) {
        self.registry.transition(id, state);
    }

    /// The final `Task.usage` of a recent turn (#2083). With the id not held,
    /// a new turn may take it between this and a read of the state: use
    /// [`Self::get_record_with_usage`] for the two together.
    pub fn get_usage(&self, id: &str) -> Option<serde_json::Value> {
        self.registry.usage.get(id)
    }

    pub fn get_state(&self, id: &str) -> Option<TaskState> {
        self.registry.get(id).map(|r| r.state)
    }

    /// The whole registry record of a recent task: state, `contextId` and
    /// last-change time, for the A2A v1 `Task` shape.
    pub fn get_record(&self, id: &str) -> Option<TaskRecord> {
        self.registry.get(id)
    }

    /// [`Self::get_record`] and that same turn's usage, once it has one.
    pub fn get_record_with_usage(
        &self,
        id: &str,
    ) -> Option<(TaskRecord, Option<serde_json::Value>)> {
        self.registry.get_with_usage(id)
    }

    /// Every recent task with its record and usage, newest first, for
    /// `ListTasks`.
    pub fn list_records(&self) -> Vec<ListedTask> {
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

    /// Stop every approval sink from being added or removed until the result
    /// is dropped, which stops a request in its cleanup.
    #[cfg(test)]
    pub(crate) async fn hold_approval_sinks_for_tests(&self) -> impl Sized + use<> {
        self.approval_sinks.clone().lock_owned().await
    }

    /// Unix timestamp of the last inbound task (`run_sync`/`start_async`).
    /// Returns 0 if no task has been handled yet.
    pub fn last_activity_at(&self) -> i64 {
        self.last_activity_at.load(Ordering::Relaxed)
    }
}
