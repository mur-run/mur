use super::*;

impl TaskRunner {
    pub fn new_stub_echo() -> Self {
        Self::with_backend(RunnerBackend::StubEcho)
    }

    pub fn new_stub_slow() -> Self {
        Self::with_backend(RunnerBackend::StubSlow)
    }

    /// Runner that replies to every turn with a misconfiguration notice instead
    /// of calling a model. Used when the configured provider has no client.
    pub fn new_stub_misconfigured(message: impl Into<String>) -> Self {
        Self::with_backend(RunnerBackend::Misconfigured(message.into()))
    }

    pub fn with_llm(client: Arc<dyn LlmClient>) -> Self {
        Self::with_backend(RunnerBackend::Llm(client))
    }

    /// A runner whose turns run inside a spawned CLI.
    ///
    /// Beside `with_llm` rather than derived from it: this backend has no
    /// `LlmClient` to hold. The CLI owns the loop, so there is no completion
    /// call for MUR to make.
    ///
    /// The socket is **not** optional in practice — without it the dispatch
    /// arm refuses rather than spawning a CLI that cannot reach MUR's tools —
    /// but it is set separately by `with_socket_path`, because the value
    /// comes from the profile's transport config and this constructor is
    /// called from places that have the backend before they have the socket.
    pub fn with_cli_spawn(b: &'static mur_common::cli_backend::CliBackend) -> Self {
        Self::with_backend(RunnerBackend::CliSpawn(b))
    }

    /// This runner's backend name when it cannot confine a turn; `None` on
    /// the built-in loop. See [`RunnerBackend::non_confining_name`].
    pub(crate) fn non_confining_backend(&self) -> Option<&'static str> {
        self.backend.non_confining_name()
    }

    #[cfg(test)]
    pub(crate) fn backend_for_test(&self) -> &RunnerBackend {
        &self.backend
    }

    #[cfg(test)]
    pub(crate) fn socket_path_for_test(&self) -> Option<&std::path::Path> {
        self.socket_path.as_deref()
    }

    pub fn with_backend(backend: RunnerBackend) -> Self {
        Self {
            backend,
            registry: Arc::new(task_registry::TaskRegistry::default()),
            cancel_signals: Arc::new(Mutex::new(HashMap::new())),
            telemetry: None,
            telemetry_provider: None,
            system_prompt: None,
            last_activity_at: Arc::new(AtomicI64::new(0)),
            skills: None,
            skills_cfg: SkillsConfig::default(),
            memory_cfg: Default::default(),
            recently_fired: Mutex::new(VecDeque::new()),
            turn_counter: AtomicU64::new(0),
            cumulative_input_tokens: AtomicU64::new(0),
            cumulative_output_tokens: AtomicU64::new(0),
            task_usage: Default::default(),
            live_task_ids: Default::default(),
            task_contents: Default::default(),
            last_input_tokens: AtomicU64::new(0),
            last_turn_truncated: AtomicBool::new(false),
            hook_chain: None,
            hook_ctx: None,
            hook_cancel: None,
            pending_approvals: None,
            shim_trust: Default::default(),
            parking: Default::default(),
            decision_store: None,
            agent_name: String::new(),
            notifier: None,
            client_notifiers: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            approval_sinks: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            one_shot_approvals: Default::default(),
            turn_flags: Default::default(),
            delegated_turns: Default::default(),
            denial_ledger: Default::default(),
            pending_wrappers: Default::default(),
            steering: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            hitl_timeout_secs: 300,
            intent: None,
            // Fail closed: an unset sandbox state refuses every `Ask` tool.
            // Production sets it from the B1 seal (`build_runner`).
            sandbox_enforcing: false,
            limits: (Default::default(), None),
            iteration_ceiling: ITERATION_CEILING,
            autonomy: mur_common::hitl::Autonomy::default(),
            tools: Default::default(),
            mcp_refresh: None,
            tools_policy: vec![],
            socket_path: None,
            secrets: None,
            scratch_dir: None,
            bash_jobs: None,
            effort: std::sync::RwLock::new(None),
            live: std::sync::OnceLock::new(),
            startup_waiver: std::sync::OnceLock::new(),
            conversations: Mutex::new(ConversationStore::default()),
            channel_conversations: None,
            session_cwd: None,
            retrieve_routes: None,
            turn_tracks: Mutex::new(HashMap::new()),
            track_roots: Default::default(),
            reviewer_registry: Default::default(),
            releases: Default::default(),
            release_store: Default::default(),
            refused_cwd: Mutex::new(HashMap::new()),
            mcp_notices: Mutex::new(HashMap::new()),
            partial_ledgers: Mutex::new(HashMap::new()),
            pre_settlement: Mutex::new(HashMap::new()),
            project_instructions: None,
            draining: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Signal this runner to stop accepting new turns. Any turn that arrives
    /// after `begin_drain()` returns a transient `TaskOutcome::Refused` so the
    /// caller can retry after the runtime restarts. In-flight turns are NOT
    /// aborted; they complete normally.
    pub fn begin_drain(&self) {
        self.draining.store(true, Ordering::SeqCst);
    }

    /// Returns `true` when no task is in `TaskState::Working`, or `false`
    /// if `timeout` elapses first.
    ///
    /// The registry retains completed/failed/cancelled entries, so the length
    /// is NOT a reliable idle indicator. Instead this polls for the absence of
    /// any `TaskState::Working` entry — which is inserted before a turn begins
    /// and transitioned to a terminal state when it ends (or is cancelled).
    /// Polls every 50 ms to stay responsive under a typical stop_timeout_secs.
    pub async fn await_idle(&self, timeout: std::time::Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            {
                if !self.registry.any_working() {
                    return true;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// Shutdown drain: wait up to `wait` for in-flight turns to finish on
    /// their own; if any are still running, cancel them and wait up to
    /// `grace` more. A cancelled turn still runs `sweep_turn_track`, so its
    /// track is promoted or kept instead of being dropped with the process
    /// (#1909). `wait + grace` must fit the service manager's stop budget.
    ///
    /// Everything after `wait` shares one deadline: every turn is signalled
    /// first, then the turns' bash jobs are killed concurrently, bounded by
    /// the same `grace`. `cancel()` kills a task's jobs one by one *before*
    /// signalling it, so N SIGTERM-ignoring jobs would push the signal
    /// N x `KILL_GRACE` past the budget — exactly the leak this exists to
    /// close. Jobs still alive at the deadline are `kill_all_jobs`'s.
    pub async fn drain(
        &self,
        wait: std::time::Duration,
        grace: std::time::Duration,
    ) -> DrainOutcome {
        self.begin_drain();
        if self.await_idle(wait).await {
            return DrainOutcome::Idle;
        }
        self.cancel_inflight(grace).await
    }

    /// The second half of [`drain`](Self::drain): cancel every in-flight
    /// turn and wait up to `grace` for them to settle. Split out so the
    /// supervisor can stop MCP servers concurrently with this grace (#2360).
    pub async fn cancel_inflight(&self, grace: std::time::Duration) -> DrainOutcome {
        let deadline = tokio::time::Instant::now() + grace;
        let ids = self.signal_inflight();
        let kills = futures::future::join_all(ids.iter().map(|id| self.kill_jobs_of(id)));
        let (_, idle) = tokio::join!(
            tokio::time::timeout_at(deadline, kills),
            self.await_idle(deadline.saturating_duration_since(tokio::time::Instant::now())),
        );
        if idle {
            DrainOutcome::Cancelled(ids.len())
        } else {
            DrainOutcome::Abandoned(ids.len())
        }
    }

    /// Fire the cancel signal of every in-flight turn at once, without
    /// waiting on their jobs. Returns the signalled task ids.
    fn signal_inflight(&self) -> Vec<String> {
        let senders: Vec<(String, tokio::sync::oneshot::Sender<()>)> = self
            .cancel_signals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .collect();
        senders
            .into_iter()
            .map(|(id, tx)| {
                let _ = tx.send(());
                id
            })
            .collect()
    }

    pub fn with_tools(self, tools: Vec<Arc<dyn crate::tools::ToolExecutor>>) -> Self {
        *self.tools.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(tools);
        self
    }

    /// Re-list hot-reloaded MCP servers at turn start (spec §5).
    pub fn with_mcp_refresh(mut self, refresh: Arc<crate::tools::refresh::McpRefresh>) -> Self {
        self.mcp_refresh = Some(refresh);
        self
    }

    /// The tool set now. A turn takes it once and keeps it, so a refresh
    /// for a later turn never changes the tools of one in flight.
    pub(crate) fn tools(&self) -> Arc<Vec<Arc<dyn crate::tools::ToolExecutor>>> {
        self.tools.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The agent's own socket, so a spawned CLI's shim can dial back in.
    ///
    /// Carried rather than derived: the runner has no profile, and the bound
    /// path is not always the canonical one — `socket_path::resolve_bind_target`
    /// relocates a long path to /tmp and symlinks it.
    pub fn with_socket_path(mut self, p: std::path::PathBuf) -> Self {
        self.socket_path = Some(p);
        self
    }

    pub fn with_tools_policy(mut self, rules: Vec<mur_common::agent::ToolRule>) -> Self {
        self.tools_policy = rules;
        self
    }

    pub fn with_secrets(mut self, vault: Arc<crate::secrets::SecretVault>) -> Self {
        self.secrets = Some(vault);
        self
    }

    /// The agent's granted scratch dir, named in the system prompt.
    pub fn with_scratch_dir(mut self, dir: Option<std::path::PathBuf>) -> Self {
        self.scratch_dir = dir;
        self
    }

    /// The bash job table (spec D3/D8), so the loop can end a task's jobs on
    /// an unattended stop or a cancel, and the supervisor every job at exit.
    pub fn with_bash_jobs(mut self, jobs: Arc<crate::tools::bash_jobs::JobTable>) -> Self {
        self.bash_jobs = Some(jobs);
        self
    }

    /// Runtime shutdown: every running bash job, whoever started it, each
    /// given `grace` after SIGTERM before SIGKILL. Bounded by `2 x grace`.
    pub async fn kill_all_jobs(&self, grace: std::time::Duration) -> usize {
        match &self.bash_jobs {
            Some(t) => t.kill_all_within(grace).await,
            None => 0,
        }
    }

    pub(super) async fn kill_jobs_of(&self, task_id: &str) {
        if let Some(t) = &self.bash_jobs {
            let n = t.kill_owned_by(task_id).await;
            if n > 0 {
                tracing::info!(task_id, jobs = n, "ended the task's running bash jobs");
            }
        }
    }

    /// Set the agent's per-turn effort (from its profile) at construction.
    pub fn with_effort(mut self, effort: Option<mur_common::llm::Effort>) -> Self {
        self.effort = std::sync::RwLock::new(effort);
        self
    }

    /// The effort this agent's own turns currently request.
    ///
    /// A poisoned lock reports `None` rather than panicking: losing the
    /// session's effort override costs a slightly different reasoning budget,
    /// while panicking here would take down a running agent mid-turn.
    pub fn effort(&self) -> Option<mur_common::llm::Effort> {
        // A session's own `/effort` wins for its turns only.
        super::turn_override::effort().or_else(|| self.effort.read().map(|g| *g).unwrap_or(None))
    }

    /// Change the effort on a running agent (murmur `/effort`, via the
    /// `effort/set` A2A method). Takes effect on the next request.
    pub fn set_effort(&self, effort: Option<mur_common::llm::Effort>) {
        if let Ok(mut g) = self.effort.write() {
            *g = effort;
        }
    }

    pub fn with_telemetry(mut self, tx: mpsc::Sender<Event>) -> Self {
        self.telemetry = Some(tx);
        self
    }

    /// Wire the per-call usage sink for production: `None` leaves it off, as
    /// the stub/test runners want. Paired with the provider id the client
    /// was built for, since `LlmResponse` carries a model but not a provider.
    pub fn with_llm_telemetry(
        mut self,
        tx: Option<mpsc::Sender<Event>>,
        provider: impl Into<String>,
    ) -> Self {
        self.telemetry = tx;
        self.telemetry_provider = Some(provider.into());
        self
    }

    pub fn with_system_prompt(mut self, prompt: Option<String>) -> Self {
        self.system_prompt = prompt;
        self
    }

    pub fn with_skills(mut self, skills: Arc<RuntimeSkills>) -> Self {
        self.skills = Some(skills);
        self
    }

    pub fn with_memory_cfg(mut self, cfg: mur_common::config::MemoryConfig) -> Self {
        self.memory_cfg = cfg;
        self
    }

    pub fn with_skills_cfg(mut self, cfg: SkillsConfig) -> Self {
        self.skills_cfg = cfg;
        self
    }

    pub fn with_hook_chain(
        mut self,
        chain: Arc<HookChain>,
        ctx: HookCtx,
        cancel: CancellationToken,
    ) -> Self {
        self.hook_chain = Some(chain);
        self.hook_ctx = Some(ctx);
        self.hook_cancel = Some(cancel);
        self
    }

    /// The registry `shim/hello` and `tool/hitl_respond` consult. Owned here
    /// because this is where tickets are issued and where the gate runs.
    pub fn shim_trust(&self) -> crate::hitl::shim_ticket::ShimTrust {
        self.shim_trust.clone()
    }

    /// What `hitl/pending` lists (#2085). Shared with the gate that parks.
    pub fn parking(&self) -> crate::hitl::parked::Parking {
        self.parking.clone()
    }

    /// #2085: let this headless turn's undecided `Ask` calls wait up to
    /// `wait` for a human (clamped to the turn's deadline once it is known)
    /// instead of being refused at once. Closed by
    /// [`Self::unregister_client_notifier`].
    pub fn open_approval_window(&self, task_id: &str, wait: std::time::Duration) {
        self.parking.open_window(task_id, wait);
    }

    pub fn with_pending_approvals(mut self, pa: HitlApprovals) -> Self {
        self.pending_approvals = Some(pa);
        self
    }

    /// What `hitl/shadow_verdict` reads (spec §9). Shared with the gate.
    pub fn reviewer_registry(&self) -> Arc<crate::hitl::reviewer_registry::ReviewerRegistry> {
        self.reviewer_registry.clone()
    }

    /// The reviewer releases of the open turns (`hitl/undo`).
    pub fn releases(&self) -> Arc<crate::hitl::release_map::ReleaseMap> {
        self.releases.clone()
    }

    /// Where reviewer releases are signed; set once by the supervisor. Unset,
    /// every release goes to the human.
    pub fn set_release_store(&self, store: Arc<crate::hitl::store::ChannelDecisionStore>) {
        let _ = self.release_store.set(store);
    }

    /// Swap in a registry the caller also holds (tests).
    pub fn with_reviewer_registry(
        mut self,
        r: Arc<crate::hitl::reviewer_registry::ReviewerRegistry>,
    ) -> Self {
        self.reviewer_registry = r;
        self
    }

    /// Persist multi-turn memory under `dir` so conversations survive a restart
    /// (issue #1199), and size stored history against `context_window` rather
    /// than a turn count (issue #1200). `None` window keeps the default budget.
    pub fn with_conversation_memory(
        self,
        dir: std::path::PathBuf,
        context_window: Option<u64>,
    ) -> Self {
        {
            let mut store = self.conversations.lock().unwrap_or_else(|e| e.into_inner());
            store.dir = Some(dir);
            if let Some(w) = context_window.filter(|w| *w > 0) {
                store.budget_tokens = (w / CONV_BUDGET_DIVISOR).max(1);
            }
            if let Some(c) = &self.channel_conversations {
                c.store
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .set_budget_tokens(store.budget_tokens);
            }
        }
        self
    }

    /// Serve channel conversations (at-mention §3.4): channels are read from
    /// `mur_home`, their cache lives under `dir/channels` with the same token
    /// budget as the task-id store, and at most `max_waiting` turns wait on
    /// one conversation before `CONVERSATION_BUSY`. Order-independent with
    /// [`Self::with_conversation_memory`]: both leave the two stores on the
    /// same token budget.
    pub fn with_channel_conversations(
        mut self,
        mur_home: std::path::PathBuf,
        dir: Option<std::path::PathBuf>,
        max_waiting: usize,
    ) -> Self {
        let budget = self
            .conversations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .budget_tokens;
        self.channel_conversations = Some(channel_conversation::ChannelConversations::new(
            mur_home,
            dir.as_deref(),
            budget,
            max_waiting,
        ));
        self
    }

    /// Sign the note that records a refused retract (retract spec §4.3) as
    /// this agent. Call after [`Self::with_channel_conversations`]; without
    /// it a refusal is audit-only and history readers would hide a message
    /// the model still receives.
    pub fn with_retract_signer(
        mut self,
        identity: std::sync::Arc<mur_common::identity::AgentIdentity>,
        key_version: u32,
    ) -> Self {
        if let Some(c) = &mut self.channel_conversations {
            c.signer = Some((identity, key_version));
        }
        self
    }

    /// Share the tools' session cwd so each turn can adopt the caller's
    /// working directory and declare it in the prompt. `allowed_roots` are the
    /// entitlement roots (read + write + agent home) a `TaskSpec.cwd` must fall
    /// under to be adopted — a client cannot point the tools somewhere the
    /// profile never granted.
    pub fn with_session_cwd(
        mut self,
        cwd: crate::tools::fs_policy::SessionCwd,
        allowed_roots: Vec<String>,
    ) -> Self {
        self.session_cwd = Some((cwd, allowed_roots));
        self
    }

    /// Load the session cwd's project instruction files into every turn's
    /// system prompt (see [`crate::project_instructions`]). Inert without
    /// [`Self::with_session_cwd`]: no working directory, no project.
    pub fn with_project_instructions(
        mut self,
        p: crate::project_instructions::ProjectInstructions,
    ) -> Self {
        self.project_instructions = Some(p);
        self
    }

    /// P3: where settled chat-gate decisions are looked up and recorded.
    pub fn with_decision_store(mut self, s: Arc<dyn crate::hitl::store::DecisionStore>) -> Self {
        self.decision_store = Some(s);
        self
    }

    /// The agent's own name — part of every chat-gate hash.
    /// The canonical agent name this runner hosts (empty on stub runners).
    pub fn agent_name(&self) -> &str {
        &self.agent_name
    }

    /// The tools a brief declares it needs that this runtime cannot offer:
    /// not registered, or denied by policy — the same inventory and the same
    /// rule list the gate consults, so preflight and gate cannot disagree
    /// (spec §3.8).
    pub fn missing_tools(&self, needs: &[String]) -> Vec<String> {
        needs
            .iter()
            .filter(|n| {
                !self.tools().iter().any(|t| t.name() == n.as_str())
                    || effective_tool_policy(&self.tools_policy, n)
                        == mur_common::agent::ToolPolicy::Deny
            })
            .cloned()
            .collect()
    }

    pub fn with_agent_name(mut self, name: impl Into<String>) -> Self {
        self.agent_name = name.into();
        self
    }

    pub fn with_notifier(mut self, tx: tokio::sync::mpsc::Sender<serde_json::Value>) -> Self {
        self.notifier = Some(tx);
        self
    }

    /// Register the connection sink that should receive this turn's HITL
    /// approval prompts, keyed by the turn's task id.
    /// `can_approve` says whether a human is reading this connection and able
    /// to answer an approval prompt. `false` makes the gate deny at once
    /// instead of waiting out `hitl.timeout_secs` for nobody.
    pub async fn register_client_notifier(
        &self,
        task_id: &str,
        tx: tokio::sync::mpsc::Sender<serde_json::Value>,
        can_approve: bool,
    ) {
        self.client_notifiers
            .lock()
            .await
            .insert(task_id.to_string(), (tx.clone(), can_approve));
        // Both, because for an in-process turn the attached client is the
        // audience and the approver. They only diverge for a spawned CLI.
        self.approval_sinks
            .lock()
            .await
            .insert(task_id.to_string(), (tx, can_approve));
    }

    /// Use `tx` as this task's approval sink for one call, but only if the
    /// task has none. Returns the sink it installed, if it did, for
    /// [`Self::drop_lent_approval_sink`].
    ///
    /// A CLI-spawn turn registers its client's sink under the turn's task id
    /// and hands that SAME id to the shim. That client (murmur, the Hub) is
    /// where a person answers with the home's token, and the shim is not: it
    /// could only relay an MCP elicitation answer nobody may have seen
    /// (#2747). So an existing sink keeps the prompt — and an existing
    /// headless or unattended sink keeps its fail-closed answer.
    pub async fn lend_approval_sink(
        &self,
        task_id: &str,
        tx: tokio::sync::mpsc::Sender<serde_json::Value>,
        can_approve: bool,
    ) -> Option<tokio::sync::mpsc::Sender<serde_json::Value>> {
        let mut map = self.approval_sinks.lock().await;
        if map.contains_key(task_id) {
            return None;
        }
        map.insert(task_id.to_string(), (tx.clone(), can_approve));
        Some(tx)
    }

    /// Remove the sink [`Self::lend_approval_sink`] installed — only if it is
    /// still the one there. A lender must not leave its sink behind, nor take
    /// a client's sink registered under the same task while it was lent.
    pub async fn drop_lent_approval_sink(
        &self,
        task_id: &str,
        lent: Option<tokio::sync::mpsc::Sender<serde_json::Value>>,
    ) {
        let Some(lent) = lent else { return };
        let mut map = self.approval_sinks.lock().await;
        if map
            .get(task_id)
            .is_some_and(|(tx, _)| tx.same_channel(&lent))
        {
            map.remove(task_id);
        }
    }

    /// Declare that nobody can answer an approval prompt for this turn.
    ///
    /// A delegated turn (`channel/delegate`) is synchronous — a fleet router is
    /// waiting on the reply — but "synchronous" is not "attended": the caller
    /// is a program. Registering nothing left the gate with no routed entry, so
    /// it fell through to asking and waited out `hitl.timeout_secs` against the
    /// agent-wide notifier that nobody was reading. The turn then returned with
    /// no agent message and nothing naming approval as the cause.
    ///
    /// The sink here is never written to: with `can_approve: false` every
    /// `Ask` call is decided by `decide_without_asking` before a prompt is
    /// built, so `pending` is always empty and the gate never runs. It exists
    /// only because the flag lives beside a sender in the same map.
    pub async fn mark_unattended(&self, task_id: &str) {
        // The receiver is dropped immediately: a send on this sink returns
        // `Err`, which is the correct fail-closed answer if a future change
        // ever routes a prompt here, and leaks nothing.
        let (tx, _) = tokio::sync::mpsc::channel(1);
        // The approval map only. Saying nobody can approve must not also say
        // nobody is watching — those became different statements.
        self.approval_sinks
            .lock()
            .await
            .insert(task_id.to_string(), (tx, false));
    }

    /// Drop the per-turn HITL sink once the turn completes.
    pub async fn unregister_client_notifier(&self, task_id: &str) {
        self.client_notifiers.lock().await.remove(task_id);
        self.approval_sinks.lock().await.remove(task_id);
        self.one_shot_approvals.lock().await.remove(task_id);
        self.delegated_turns.lock().await.remove(task_id);
        self.turn_flags
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(task_id);
        self.pending_wrappers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(task_id);
        self.parking.close_window(task_id);
    }

    /// Make this turn's tool approvals one-shot (#1783): the gate always asks
    /// and the answer is not recorded as the agent's decision. Cleared by
    /// [`Self::unregister_client_notifier`].
    pub async fn mark_one_shot_approvals(&self, task_id: &str) {
        self.one_shot_approvals
            .lock()
            .await
            .insert(task_id.to_string());
    }

    /// #2150: this turn is one step of a fleet run (`channel/delegate`). An
    /// `Ask` call nobody can approve is refused to the model as a withdrawn
    /// tool — nothing runs, the model is told to finish without it — instead
    /// of ending the turn with `hitl_approval_required`, which threw away the
    /// deliverable the model had already finished and skipped every step
    /// downstream. Pair with [`Self::mark_unattended`]. Cleared by
    /// [`Self::unregister_client_notifier`].
    pub async fn mark_delegated(&self, task_id: &str) {
        self.delegated_turns
            .lock()
            .await
            .insert(task_id.to_string());
    }

    /// Register a steering sender for the given task id.
    pub async fn register_steering(&self, task_id: &str, tx: tokio::sync::mpsc::Sender<String>) {
        self.steering.lock().await.insert(task_id.to_string(), tx);
    }

    /// Drop the steering sender once the turn completes.
    pub async fn unregister_steering(&self, task_id: &str) {
        self.steering.lock().await.remove(task_id);
    }

    /// Push a steering message to the running task; errors if no such task.
    pub async fn inject_steering(
        &self,
        task_id: &str,
        msg: String,
    ) -> Result<(), crate::protocol::a2a_server::HandlerError> {
        let tx = self.steering.lock().await.get(task_id).cloned();
        match tx {
            Some(tx) => tx.send(msg).await.map_err(|_| {
                crate::protocol::a2a_server::HandlerError::TaskNotFound(task_id.to_string())
            }),
            None => Err(crate::protocol::a2a_server::HandlerError::TaskNotFound(
                task_id.to_string(),
            )),
        }
    }

    pub fn with_hitl_timeout_secs(mut self, secs: u32) -> Self {
        self.hitl_timeout_secs = secs;
        self
    }

    /// Layer 3: a model that may raise a `bash` call's tier, never lower it.
    pub fn with_intent_checker(mut self, c: Arc<crate::hitl::intent::IntentChecker>) -> Self {
        self.intent = Some(c);
        self
    }

    /// Whether the B1 sandbox is enforcing for this process (D2 / D2b).
    pub fn with_sandbox_enforcing(mut self, enforcing: bool) -> Self {
        self.sandbox_enforcing = enforcing;
        self
    }

    /// The two scopes the runtime can see: `config.yaml limits:` and the
    /// agent's own `profile.yaml limits:`. Resolved per turn in `bounds_for`.
    pub fn with_limits(
        mut self,
        global: mur_common::limits::Limits,
        agent: Option<mur_common::limits::Limits>,
    ) -> Self {
        self.limits = (global, agent);
        self
    }

    /// Attach the hot-reloaded settings. Once per runner: the supervisor
    /// calls it right after the runner is built; a second call is ignored.
    pub fn attach_live(&self, live: Arc<crate::live_profile::LiveSettings>) {
        let _ = self.live.set(live);
    }

    /// Attach this boot's `--no-hitl` waiver. Once per runner, before any
    /// transport starts; a second call is ignored.
    pub fn attach_startup_waiver(&self, waiver: mur_common::hitl::startup_waiver::StartupWaiver) {
        let _ = self.startup_waiver.set(waiver);
    }

    /// The profile settings this turn runs under, read once at its start so
    /// an edit landing mid-turn cannot give one turn two answers. With live
    /// settings attached, an edited `profile.yaml` / `config.yaml` is picked
    /// up here; a bad edit leaves the last good version (see `live_profile`).
    pub(super) fn turn_settings(&self) -> TurnSettings {
        match self.live.get() {
            Some(live) => {
                let p = live.profile.current();
                TurnSettings {
                    global_limits: (*live.global_limits.current()).clone(),
                    agent_limits: p.limits.clone(),
                    autonomy: p.hitl.autonomy.unwrap_or_default(),
                }
            }
            None => TurnSettings {
                global_limits: self.limits.0.clone(),
                agent_limits: self.limits.1.clone(),
                autonomy: self.autonomy,
            },
        }
    }

    /// What bounds this turn. Errors only when a file carries an unparsable
    /// value — surfaced as a failed task that names the key, per spec §4. With
    /// live settings attached that only happens at boot: a reload carrying an
    /// unparsable value is refused and the previous one keeps serving.
    pub(super) fn bounds_for(
        &self,
        spec: &TaskSpec,
        settings: &TurnSettings,
    ) -> Result<crate::bounds::TurnBounds, TaskError> {
        crate::bounds::resolve_bounds(
            spec.attended,
            &settings.global_limits,
            settings.agent_limits.as_ref(),
            spec.deadline_secs,
            std::time::Instant::now(),
        )
        .map_err(|e| task_error("limits", format!("limits: {e}"), false))
    }

    /// Issue #001: the turn-continuation policy, read from the agent's
    /// `hitl.autonomy`. Absent → `Autonomy::Ask`, the handback.
    pub fn with_autonomy(mut self, a: mur_common::hitl::Autonomy) -> Self {
        self.autonomy = a;
        self
    }

    /// Lower the diagnostic ceiling so a scripted stub loop ends. Production
    /// never calls this: the ceiling is not a setting (spec §6).
    #[cfg(test)]
    pub(crate) fn with_iteration_ceiling(mut self, n: u32) -> Self {
        self.iteration_ceiling = n;
        self
    }
}

/// One turn's view of the hot-reloadable settings.
#[derive(Debug, Clone)]
pub(super) struct TurnSettings {
    pub global_limits: mur_common::limits::Limits,
    pub agent_limits: Option<mur_common::limits::Limits>,
    pub autonomy: mur_common::hitl::Autonomy,
}

/// How a shutdown [`TaskRunner::drain`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainOutcome {
    /// Every turn finished on its own.
    Idle,
    /// N turns were cancelled and all of them settled within the grace.
    Cancelled(usize),
    /// N turns were cancelled but some were still running when grace ran out.
    Abandoned(usize),
}
