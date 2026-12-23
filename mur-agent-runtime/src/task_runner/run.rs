use super::*;
use mur_common::channel::BackgroundEnd;

impl TaskRunner {
    pub async fn run_sync(&self, spec: TaskSpec) -> TaskOutcome {
        self.run_recorded(spec, None, None).await
    }

    /// Like `run_sync`, but forwards each LLM token delta to `sink` as it is
    /// generated (used by message/send streaming). The final task is returned
    /// as usual once generation completes.
    pub async fn run_sync_streaming(
        &self,
        spec: TaskSpec,
        sink: tokio::sync::mpsc::Sender<crate::llm::StreamDelta>,
        steer_rx: Option<tokio::sync::mpsc::Receiver<String>>,
    ) -> TaskOutcome {
        self.run_recorded(spec, Some(sink), steer_rx).await
    }

    pub(super) async fn run_sync_inner(
        &self,
        mut spec: TaskSpec,
        sink: Option<tokio::sync::mpsc::Sender<crate::llm::StreamDelta>>,
        steer_rx: Option<tokio::sync::mpsc::Receiver<String>>,
    ) -> TaskOutcome {
        // Reject new turns immediately when the runtime is draining for restart.
        // This is a transient failure — callers should retry after the agent
        // comes back up. We do NOT register the task in the registry, so
        // `await_idle` will not be blocked by this rejection.
        // R9 (channel consult): a tool allowlist or consult scope binds only
        // the built-in loop.
        // Any other backend runs tools MUR never sees, so a confined turn is
        // refused there before anything is registered or spawned.
        if let Some(backend) = self.backend.confinement_refusal(&spec) {
            let id = spec
                .task_id
                .clone()
                .unwrap_or_else(|| format!("task-{}", Uuid::now_v7()));
            let now = chrono::Utc::now().to_rfc3339();
            return TaskOutcome::Failed(Task {
                id,
                state: TaskState::Failed,
                messages: vec![spec.input],
                created_at: now.clone(),
                completed_at: Some(now),
                error: Some(task_error(
                    "backend_cannot_confine",
                    format!(
                        "this turn restricts its tools or read scope, which only the built-in loop can enforce; \
                         the `{backend}` backend runs tools MUR cannot confine"
                    ),
                    false,
                )),
                usage: None,
                artifacts: None,
            });
        }
        if self.draining.load(Ordering::SeqCst) {
            let id = spec
                .task_id
                .clone()
                .unwrap_or_else(|| format!("task-{}", Uuid::now_v7()));
            let now = chrono::Utc::now().to_rfc3339();
            return TaskOutcome::Failed(Task {
                id,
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
            });
        }
        // Record real inbound activity so idle triggers measure genuine
        // quiescence. Previously only `start_async` (a non-production path)
        // bumped this, leaving `last_activity_at` permanently 0 and causing
        // every idle trigger to fire on its first tick.
        self.last_activity_at
            .store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
        // Use the caller-supplied id when present so the client can cancel by an
        // id it already holds; otherwise generate one (back-compatible).
        let id = spec
            .task_id
            .clone()
            .unwrap_or_else(|| format!("task-{}", Uuid::now_v7()));
        self.registry
            .begin(&id, spec.context_task_id.as_deref(), TaskState::Working);

        // Register a cancel signal so `tasks/cancel{id}` can abort this in-flight
        // generation. Mirrors `start_async`, but for the inline return-value path.
        let (tx_cancel, mut rx_cancel) = oneshot::channel::<()>();
        self.cancel_signals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone(), tx_cancel);

        // THIS turn's ledger: every LLM call made while `generation` is polled
        // records into it (task-local, see `turn_models::scope`), so a turn
        // overlapping this one on the same runner can neither erase nor add to
        // what this turn reports in `Task.usage` (#2083).
        let models = std::sync::Arc::new(turn_models::TurnModels::default());
        // Same for the truncation flag: it describes THIS turn only.
        self.last_turn_truncated.store(false, Ordering::Relaxed);

        let output_artifact_path = spec.output_artifact_path.clone();
        // At-mention §3.4: a channel turn is admitted (manifest gate → lock →
        // locked read → reconcile) before anything else of the turn runs, and
        // holds its conversation's lock until the turn ends. A refusal is a
        // failed task carrying the §7 code; nothing is remembered.
        let (channel_turn, channel) = match &spec.channel {
            Some(ctx) => match self
                .admit_channel_turn(ctx, &text_of(&spec.input), &mut rx_cancel)
                .await
            {
                None => return self.cancelled_before_admission(id, ctx, spec.input).await,
                Some(Ok(Some(t))) => (Some(t), Some(ctx.clone())),
                Some(Ok(None)) => (None, None),
                Some(Err(e)) => {
                    self.cancel_signals
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                    self.settle_unstarted(&id, Some(ctx), &e.to_string()).await;
                    self.set_state(&id, TaskState::Failed);
                    return TaskOutcome::Failed(
                        crate::protocol::methods::message_send::failed_task_before_start(
                            Some(id),
                            spec.input,
                            channel_gate::wire_code(&e),
                            &e.to_string(),
                        ),
                    );
                }
            },
            None => (None, None),
        };
        // §3.1/§3.11 (E1, live since C2): an event that only claims to be the
        // human's runs as an agent-originated turn — read-only, nobody to
        // approve — whatever the caller asked for. A backend that cannot
        // confine its tools refuses it instead.
        if channel_turn
            .as_ref()
            .is_some_and(|t| channel_gate::demote(&t.originator))
        {
            if let Some(backend) = self.backend.non_confining_name() {
                self.cancel_signals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                let msg = format!(
                    "this turn's channel event is not signed by the human, so it runs \
                     read-only; the `{backend}` backend runs tools MUR cannot confine"
                );
                self.settle_unstarted(&id, channel.as_ref(), &msg).await;
                self.set_state(&id, TaskState::Failed);
                return TaskOutcome::Failed(
                    crate::protocol::methods::message_send::failed_task_before_start(
                        Some(id),
                        spec.input,
                        "backend_cannot_confine",
                        &msg,
                    ),
                );
            }
            spec.tool_allowlist = Some(channel_gate::confined_tools());
            spec.attended = false;
            self.mark_unattended(&id).await;
        }
        // Held to the end of the turn: dropping it admits the next waiter.
        let (_channel_permit, channel_prior) = match channel_turn {
            Some(t) => (Some((t.permit, t.lease)), Some(t.prior)),
            None => (None, None),
        };
        let channel = channel.as_ref();
        self.adopt_cwd(&id, spec.context_task_id.as_deref(), spec.cwd.as_deref());
        // #2581: carry the conversation's open refusals into this turn.
        self.denial_ledger
            .begin_turn(&id, spec.context_task_id.as_deref());
        // Eager, before the prompt names the working directory: the model
        // must be handed the track path, never the project (spec §4.1).
        self.begin_turn_track(&id).await;
        let generation = async {
            // Inside the cancellable future: re-listing a server that never
            // answers must not outlive a `tasks/cancel` (the re-list is also
            // bounded, for the turn nobody cancels).
            self.refresh_mcp_tools(&id).await;
            match &self.backend {
                RunnerBackend::StubEcho => Ok((echo_response(&spec.input), None)),
                RunnerBackend::StubSlow => {
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    Ok((echo_response(&spec.input), None))
                }
                RunnerBackend::Misconfigured(message) => Ok((text_response(message), None)),
                RunnerBackend::CliSpawn(backend) => {
                    let Some(socket) = self.socket_path.clone() else {
                        // Fail closed and say why: without the socket the
                        // shim cannot dial back, so the CLI would run with
                        // no MUR tools at all — a working-looking turn with
                        // none of the guarantees.
                        return Ok((
                            text_response(
                                "cli-spawn backend has no agent socket configured; refusing to spawn",
                            ),
                            None,
                        ));
                    };
                    let shim = std::env::current_exe()
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|_| "mur-agent-runtime".to_string());
                    // Revoked when `ticket` drops at the end of this arm —
                    // success, error and cancellation alike.
                    let ticket = self.shim_trust.issue(&id);
                    let reply = crate::cli_spawn::run_turn(crate::cli_spawn::SpawnRequest {
                        backend,
                        ticket: Some(&ticket),
                        mur_home: &mur_common::trust::mur_home(),
                        shim_bin: &shim,
                        socket: &socket,
                        task_id: &id,
                        prompt: &text_of(&spec.input),
                        // The same sink the gateway track writes to. A spawned
                        // turn is watchable for the same reason and by the same
                        // frame; murmur needs no knowledge of which track ran.
                        deltas: sink,
                    })
                    .await
                    // `recoverable: false` — a spawn that failed to start,
                    // or a CLI that exited non-zero, does not become healthy
                    // by running the same turn again.
                    .map_err(|e| task_error("cli_spawn_failed", format!("{e}"), false))?;
                    Ok((text_response(&reply), None))
                }
                RunnerBackend::Llm(agent_client) => {
                    // A session that ran `/model` brings its own client.
                    let client =
                        &super::turn_override::client().unwrap_or_else(|| agent_client.clone());
                    if self.pending_approvals.is_some() {
                        let mut system = self
                            .prepare_system_prompt(
                                &id,
                                &spec.input,
                                spec.active_fleet.as_deref(),
                                spec.active_team.as_deref(),
                            )
                            .await
                            .unwrap_or_default();
                        // Append the artifact-output rule when the caller set an
                        // output path — tells the agent to write the file and
                        // return ONLY the path, never the content (avoiding
                        // re-typing corruption, #715 Part B).
                        if let Some(ref path) = output_artifact_path {
                            let rule = ARTIFACT_RULE.replace("{path}", &path.to_string_lossy());
                            system.push_str(&rule);
                        }
                        // Resolved before the first LLM call so an unparsable
                        // limits: value fails the task naming the key (§4).
                        let settings = self.turn_settings();
                        let bounds = self.bounds_for(&spec, &settings)?;
                        // #2085: a parked approval must not outlive the turn.
                        self.parking.clamp_window(&id, bounds.deadline);
                        self.run_agentic_loop(
                            &id,
                            client.as_ref(),
                            system,
                            &spec.input,
                            spec.context_task_id.as_deref(),
                            sink,
                            steer_rx,
                            spec.intent,
                            bounds,
                            settings.autonomy,
                            spec.tool_allowlist.as_deref(),
                            channel_prior,
                        )
                        .await
                    } else {
                        self.run_llm(
                            &id,
                            client.as_ref(),
                            &spec.input,
                            spec.context_task_id.as_deref(),
                            spec.active_fleet.as_deref(),
                            spec.active_team.as_deref(),
                            output_artifact_path.as_deref(),
                            sink,
                            spec.intent,
                            channel_prior,
                        )
                        .await
                        .map(|m| (m, None))
                    }
                }
            }
        };

        // Race generation against the cancel signal. On cancel, the generation
        // future is dropped (Rust async cancellation aborts the in-flight LLM
        // call) and we return a Cancelled task so message/send terminates the
        // stream cleanly.
        let generation = turn_models::scope(models.clone(), generation);
        // Channel consult C4: the asker's read scope is bound to THIS turn's
        // generation only, before the system prompt and the pinned project
        // instructions are built inside it. It is dropped with the future on
        // every outcome, cancel included (R10).
        let generation = consult_scope::scope(spec.consult_scope.clone(), generation);
        // Per-session `/model` / `/effort`: bound to this turn alone, so
        // another window's turn on the same runner keeps its own.
        let generation = super::turn_override::scope(spec.session_override.clone(), generation);
        // #2464: tools that record where a request came from (`remind`) read
        // the turn's conversation from here.
        let generation =
            super::origin_channel::scope(channel.map(|c| c.channel_id.clone()), generation);
        let result: Option<Result<(Message, Option<LoopExit>), TaskError>> = tokio::select! {
            r = generation => Some(r),
            _ = &mut rx_cancel => None,
        };

        // Whatever way the turn ended, its track must not outlive it.
        self.sweep_turn_track(&id).await;
        // Taken on every outcome so the table never grows; only a successful
        // reply carries them. A failed turn's notices are not repeated: refusals
        // stay in `mur agent doctor`.
        let mcp_notices = self.take_mcp_notices(&id);
        // The reply text before its settlement card, for the channel store's
        // provisional tail. Taken on every outcome so the table never grows.
        let pre_settlement = self.take_pre_settlement(&id);

        // Always remove the cancel entry (success, failure, or cancel) to avoid
        // leaking senders in `cancel_signals`.
        self.cancel_signals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);

        // Real token usage for THIS turn, from its own ledger. Reported on
        // EVERY outcome — a turn that burned tokens then failed or was
        // cancelled must still be accounted, or the fleet budget guard would
        // under-count (the dangerous direction for a spend cap).
        let token_usage = || {
            let (input_tokens, output_tokens) = models.totals();
            // `model_ref` = the winning model of the most recent successful LLM
            // call this turn (None for stub/misconfigured backends). `route_reason`
            // is a best-effort label derived from `spec.intent` alone — NOT the
            // real per-call `FallbackLlmClient::selection_reason` outcome (that
            // lives behind the `LlmClient` trait object and isn't threaded back
            // through `LlmResponse`; wiring it through would mean growing the
            // trait's return type across every provider, a bigger refactor than
            // this field is worth). "smart-background" here means "this request
            // was tagged Background and therefore eligible for Smart routing",
            // not "Smart definitely picked the cheap model".
            let model_ref = models.last_model();
            let route_reason = match spec.intent {
                RequestIntent::Interactive => "interactive",
                RequestIntent::Background(_) => "smart-background",
            };
            let mut usage = serde_json::json!({
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
                "context_tokens": self.last_input_tokens.load(Ordering::Relaxed),
                "model_ref": model_ref,
                // The totals above split by the model that answered each call:
                // a routed turn mixes models, and pricing the sum at any one of
                // their rates is wrong for the rest (#2083).
                "by_model": models.to_json(),
                "route_reason": route_reason,
            });
            // Additive: present (true) only when the final generation was cut
            // off at the max_tokens ceiling, so existing consumers of the
            // usage JSON are unaffected (#715).
            if self.last_turn_truncated.load(Ordering::Relaxed) {
                usage["truncated"] = true.into();
            }
            usage
        };

        let now = chrono::Utc::now().to_rfc3339();
        let result = match result {
            None => {
                // Usage before the terminal state: `tasks/get` reads them
                // apart, and an ended turn must never look usage-less (#2090).
                let mut usage = token_usage();
                usage[REMEMBERED_KEY] = true.into();
                self.task_usage.insert(&id, usage.clone());
                // #2071: what ran before the cancel is still the next turn's
                // context. Before `Cancelled` is set, as with usage.
                let marker = self.remember_ended_turn(
                    &id,
                    spec.context_task_id.as_deref(),
                    channel,
                    &spec.input,
                    crate::turn_ledger::StopKind::Cancelled,
                );
                self.settle_background_reply(&id, channel, BackgroundEnd::Stopped, &marker)
                    .await;
                self.set_state(&id, TaskState::Cancelled);
                return TaskOutcome::Cancelled(Task {
                    id,
                    state: TaskState::Cancelled,
                    messages: vec![spec.input],
                    created_at: now.clone(),
                    completed_at: Some(now),
                    error: None,
                    artifacts: None,
                    usage: Some(usage),
                });
            }
            Some(r) => r,
        };
        match result {
            Ok((reply, stop)) => {
                // Persist this turn into multi-turn chat memory keyed by `id`, so
                // the next send (context.task_id == id) recalls it. The parked
                // checkpoint is stale once the reply carries the real ledger.
                self.take_partial_ledger(&id);
                let pre_settlement = pre_settlement.unwrap_or_else(|| text_of(&reply));
                self.remember_turn(
                    &id,
                    spec.context_task_id.as_deref(),
                    channel,
                    &spec.input,
                    &reply,
                    &pre_settlement,
                );
                // The text the provisional tail holds, so the next turn's
                // reconcile confirms it instead of dropping it.
                self.settle_background_reply(&id, channel, BackgroundEnd::Done, &pre_settlement)
                    .await;
                // Artifact detection (#715 Part B): when the caller set an
                // output_artifact_path and the agent wrote to it, replace the
                // reply with a short path reference and populate Task.artifacts
                // so callers read the file byte-by-byte instead of re-typing
                // content through another LLM.
                let artifacts = output_artifact_path.and_then(|p| detect_artifact(&p));
                let reply = if let Some(ref arts) = artifacts {
                    Message {
                        role: reply.role.clone(),
                        parts: vec![MessagePart::Text {
                            text: format!(
                                "[Artifact: {} ({} bytes)]",
                                arts[0].path, arts[0].size_bytes
                            ),
                        }],
                    }
                } else {
                    reply
                };
                // Footers go on after the artifact rewrite, which replaces the
                // reply's parts: a notice dropped there is never said again.
                // A refused `TaskSpec.cwd` is the user's problem to fix (grant
                // or restart), so it goes in the reply they read — same
                // footer discipline as a refused write in bash's output.
                let reply = match self.take_refused_cwd_hint(&id) {
                    Some(note) => append_note(reply, &note),
                    None => reply,
                };
                let reply = match mcp_notices {
                    Some(n) => n.apply(reply),
                    None => reply,
                };
                // Report this turn's real token usage (delta of the lifetime
                // counters) so callers — notably the fleet budget guard — can
                // account actual spend instead of a projection. When a budget
                // forced an early, graceful exit, also surface the reason +
                // iteration count so callers can tell a truncated completion
                // from a natural one (the task still reports Completed — work is
                // preserved, not failed).
                let mut usage_obj = token_usage();
                if let Some(exit) = stop {
                    usage_obj["stop_reason"] = exit.reason.as_str().into();
                    usage_obj["iterations"] = exit.iterations.into();
                }
                let mut usage = Some(usage_obj);
                // Attach artifacts to the task result so callers find them in
                // the same JSON as the reply (additive: absent on non-artifact
                // turns, so existing consumers are unaffected).
                if let Some(ref arts) = artifacts {
                    let u = usage.get_or_insert_with(|| serde_json::json!({}));
                    u["artifacts"] = serde_json::to_value(arts).unwrap_or_default();
                }
                if let Some(u) = &usage {
                    self.task_usage.insert(&id, u.clone());
                }
                // Only now: an ended turn's usage is already readable (#2090).
                self.set_state(&id, TaskState::Completed);
                TaskOutcome::Completed(Task {
                    id,
                    state: TaskState::Completed,
                    messages: vec![spec.input, reply],
                    created_at: now.clone(),
                    completed_at: Some(now),
                    error: None,
                    usage,
                    artifacts,
                })
            }
            Err(err) => {
                // A provider/runtime failure must surface as Failed with a
                // populated `error` — not a Completed task whose reply body
                // happens to contain "llm error:". Callers (message/send) and
                // the scheduler's `Failed` branch rely on this distinction.
                tracing::warn!(
                    task_id = %id,
                    code = %err.code,
                    error = %err.message,
                    "task failed"
                );
                let mut usage = token_usage();
                // Tells the client it may thread the next turn onto this one.
                // Threading onto a key the runtime never stored would blank
                // the conversation, so a client must see this flag first.
                usage[REMEMBERED_KEY] = true.into();
                self.task_usage.insert(&id, usage.clone());
                // #2071: a turn that ended in a denied or timed-out approval
                // (or a provider error) used to vanish from history, so the
                // next turn had no record of the request or of the work done
                // before the gate closed. Remember it with a marker in the
                // reply slot and whatever ledger the loop had built.
                let marker = self.remember_ended_turn(
                    &id,
                    spec.context_task_id.as_deref(),
                    channel,
                    &spec.input,
                    crate::turn_ledger::StopKind::Failed {
                        error: err.message.clone(),
                    },
                );
                self.settle_background_reply(&id, channel, BackgroundEnd::Failed, &marker)
                    .await;
                self.set_state(&id, end_state_for(&err));
                TaskOutcome::Failed(Task {
                    id,
                    state: TaskState::Failed,
                    messages: vec![spec.input],
                    created_at: now.clone(),
                    completed_at: Some(now),
                    error: Some(err),
                    artifacts: None,
                    // Account tokens already burned before the failure (a long
                    // agentic turn can error after real spend) — never drop it.
                    usage: Some(usage),
                })
            }
        }
    }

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

/// Append a runtime note to the reply's last text part (or as a new part).
pub(super) fn append_note(mut reply: Message, note: &str) -> Message {
    match reply.parts.iter_mut().rev().find_map(|p| match p {
        MessagePart::Text { text } => Some(text),
        _ => None,
    }) {
        Some(text) => {
            text.push_str("\n\n");
            text.push_str(note);
        }
        None => reply.parts.push(MessagePart::Text {
            text: note.to_string(),
        }),
    }
    reply
}

impl TaskRunner {
    /// #2712: a channel turn moved to the background has no client left to
    /// persist its reply, so the runtime writes it. A no-op for every other
    /// turn. Runs before the turn's window closes, which clears the flags.
    /// #2748 review: a channel turn refused before it ran (its channel gate,
    /// or a backend that cannot confine it) still settles, or one the user
    /// backgrounded while it waited for its channel's lock would leave no
    /// line at all: murmur handed the write over and the runtime never wrote.
    async fn settle_unstarted(
        &self,
        id: &str,
        channel: Option<&crate::protocol::methods::message_send::ChannelContext>,
        error: &str,
    ) {
        use mur_common::channel::{TURN_STOP_FAILED, turn_ended_marker};
        let marker = turn_ended_marker(TURN_STOP_FAILED, Some(error));
        self.settle_background_reply(id, channel, BackgroundEnd::Failed, &marker)
            .await;
    }

    pub(super) async fn settle_background_reply(
        &self,
        id: &str,
        channel: Option<&crate::protocol::methods::message_send::ChannelContext>,
        end: BackgroundEnd,
        text: &str,
    ) {
        // Settled on every channel turn, owned or not: from here a move to
        // the background is refused, so the reply cannot fall between us
        // and a client that stopped tracking the turn.
        let Some(ch) = channel else { return };
        if !self.parking.settle_reply(id) {
            return;
        }
        let Some(writer) = self.reply_writer() else {
            return;
        };
        let (task_id, channel_id, text) = (id.to_string(), ch.channel_id.clone(), text.to_string());
        let reply_to_seq = ch.channel_seq;
        // Awaited, so the reply is in the channel before the turn's outcome
        // is: a client that reads the channel on `completed` finds it.
        let write = tokio::task::spawn_blocking(move || {
            writer.write(super::turn_background::BackgroundReply {
                task_id: &task_id,
                channel_id: &channel_id,
                end,
                text: &text,
                reply_to_seq,
            });
        });
        if let Err(e) = write.await {
            tracing::error!(
                target: super::channel_conversation::AUDIT,
                task_id = id,
                error = %e,
                "background reply writer panicked"
            );
        }
    }
}

/// The registry state a failed turn ends in: `Rejected` when a human denied
/// an approval (A2A v1 `TASK_STATE_REJECTED`), `Failed` otherwise. Only the
/// registry sees it; the returned `Task` stays `Failed` on the legacy wire.
pub(super) fn end_state_for(err: &TaskError) -> TaskState {
    if err.code == super::HITL_DENIED {
        TaskState::Rejected
    } else {
        TaskState::Failed
    }
}

#[cfg(test)]
mod end_state_tests {
    use super::*;

    fn err(code: &str) -> TaskError {
        task_error(code, String::new(), false)
    }

    #[test]
    fn only_a_human_denial_ends_as_rejected() {
        assert_eq!(end_state_for(&err(HITL_DENIED)), TaskState::Rejected);
        for code in [HITL_APPROVAL_REQUIRED, "llm_error", "deadline_exceeded"] {
            assert_eq!(end_state_for(&err(code)), TaskState::Failed, "{code}");
        }
    }
}
