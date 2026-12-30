//! Task state machine and orchestration (§8.3).
//! P0a only implements `run_sync` fully; streaming is P0b.

use crate::hitl::HitlApprovals;
use crate::hooks::{HookChain, HookCtx, PromptView, ToolCall, ToolResult};
use crate::llm::{LlmClient, LlmError, LlmRequest, RequestIntent};
use crate::skills::RuntimeSkills;
use crate::skills::injector::inject_layer2;
use crate::skills::trigger_matcher::{format_layer3, layer3_body, match_prompt};
use crate::telemetry_writer::{Event, SkillOutcome};
use mur_common::a2a::{Message, MessagePart, Task, TaskError, TaskState};
use mur_common::config::SkillsConfig;
use mur_common::skill::McpInventory;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod agentic_loop;
pub(crate) mod ask_origin;
mod builder;
pub(crate) mod channel_conversation;
pub(crate) mod channel_gate;
pub use builder::DrainOutcome;
mod background_spool;
pub mod consult_scope;
mod conversation;
pub(crate) mod denial_ledger;
pub(crate) mod deny_hint;
mod helpers;
mod live_task_ids;
pub(crate) use live_task_ids::EndedTurn;
mod mcp_reload;
pub(crate) mod origin_channel;
mod reviewer_wiring;
mod run;
mod step;
mod system_prompt;
mod task_contents;
mod task_control;
mod task_registry;
pub(crate) mod task_subscribers;
mod task_usage;
pub(crate) use task_control::CancelRefusal;
pub(crate) use task_registry::TaskRegistry;
pub use task_registry::{ListedTask, TaskRecord};
pub(crate) use task_subscribers::is_terminal as is_terminal_state;
mod track_close;
mod track_reclaim;
mod turn_background;
pub(crate) mod turn_models;
pub mod turn_override;
mod turn_retrieve;
mod turn_track;
mod unsettled;

use conversation::*;
pub(crate) use helpers::*;
#[cfg(test)]
use system_prompt::*;

#[derive(Debug, Clone)]
pub struct TaskSpec {
    pub input: Message,
    pub context_task_id: Option<String>,
    /// Caller-supplied task id. When `Some`, the runner uses it verbatim so the
    /// client can cancel by an id it already holds; when `None` the runner
    /// generates one (back-compatible).
    pub task_id: Option<String>,
    /// Active fleet name for this turn, derived from a `fleet-<name>` channel id
    /// by the `channel/delegate` handler. Drives fleet-scoped skill injection;
    /// `None` for non-fleet turns, so fleet-scoped skills stay hidden outside
    /// their fleet (fail-closed).
    pub active_fleet: Option<String>,
    /// Active team id for this turn, derived from the fleet's `team_id` field
    /// by the `channel/delegate` handler. Drives team-scoped skill injection;
    /// `None` for non-fleet turns or fleets without a team (fail-closed).
    pub active_team: Option<String>,
    /// Why this turn is being run (see `RequestIntent`). Deliberately NOT
    /// `Default`-derived on `TaskSpec` — every construction site must state
    /// its intent explicitly so an interactive (user-facing) call site can
    /// never silently fall through to `Background` (which would make it
    /// eligible for Smart cheap-model routing). Runtime-initiated call
    /// sites (cron scheduler, idle scheduler, watch scheduler) tag
    /// `Background`; chat / A2A `message/send` / `channel/delegate` tag
    /// `Interactive`.
    pub intent: RequestIntent,
    /// When set, the LLM is instructed to write its complete output to this
    /// file path and return only the path in its reply. After the task
    /// completes, the runtime verifies the file exists, computes its hash,
    /// populates `Task.artifacts`, and replaces the assistant reply with a
    /// short `[File: path]` reference. Callers then read the file
    /// byte-by-byte instead of re-typing content through another LLM
    /// (issue #715 Part B).
    pub output_artifact_path: Option<std::path::PathBuf>,
    /// The caller's working directory for this turn (`context.cwd` on the
    /// wire). The harness owns the working directory, not the model: when set
    /// and entitled, it becomes the session cwd the tools resolve against and
    /// is declared in the system prompt every turn. `None` leaves the session
    /// cwd where it is.
    pub cwd: Option<std::path::PathBuf>,
    /// Is a person watching this turn and able to stop it by hand? Attended
    /// turns have no deadline and a stuck clock that only warns (spec §3.2).
    /// Deliberately not defaulted: every construction site says which it is,
    /// the way it already says `intent`. `message/send` passes its
    /// `can_approve`; `channel/delegate` and every runtime scheduler pass
    /// `false`.
    pub attended: bool,
    /// The launching scope's REMAINING clock, in seconds — a fleet delegating
    /// with twelve minutes left passes 720 (spec §3.4). `None` = resolve the
    /// deadline from `profile.yaml` → `config.yaml` → built-in.
    pub deadline_secs: Option<u64>,
    /// The only tools this turn may use, by name. `None` = every tool the
    /// runner holds (the normal case). When set, the built-in loop both
    /// offers and dispatches from it: a model can emit a call for a tool it
    /// was not shown, so filtering the offer alone would not hold. Binds only
    /// the built-in loop, so `run_sync` refuses a spec carrying one on any
    /// other backend (channel consult, R9).
    pub tool_allowlist: Option<Vec<String>>,
    /// Channel consult (§D4): the asking agent's read scope. `None` for every
    /// ordinary turn. When set, `run_sync` binds it to this turn only, and
    /// every read the turn makes must pass both the runner's own policy and
    /// this one. Only the consult handler sets it; like `tool_allowlist` it
    /// binds only the built-in loop (R9).
    pub consult_scope: Option<Arc<consult_scope::ConsultScope>>,
    /// `context.channel_id` + `context.channel_seq` (at-mention §3.4): the
    /// turn belongs to a channel conversation and its history comes from the
    /// channel log. `None` keeps the task-id keyed history unchanged.
    pub channel: Option<crate::protocol::methods::message_send::ChannelContext>,
    /// The caller session's own `/model` / `/effort` (`params.session_id` on
    /// `message/send`). `None` = the agent's. Only `message/send` sets it.
    pub session_override: Option<turn_override::TurnOverride>,
}

#[derive(Debug)]
pub enum TaskOutcome {
    Completed(Task),
    Failed(Task),
    Cancelled(Task),
    /// Refused before it was registered: whatever the runner holds under
    /// this id (state, usage, contents) belongs to another turn.
    Refused(Task),
}

#[derive(Clone)]
pub enum RunnerBackend {
    StubEcho,
    StubSlow,
    /// The agent's configured model provider has no client in this runtime
    /// (e.g. `deepseek`). Rather than silently echoing input — which looks
    /// alive but parrots — every turn replies with this misconfiguration
    /// message so the user sees exactly what to fix.
    Misconfigured(String),
    Llm(Arc<dyn LlmClient>),
    /// The turn runs inside a spawned coding CLI, which owns the loop while
    /// MUR owns the tools. Not an `LlmClient`: there is no completion call to
    /// make here, so it cannot be one of those.
    CliSpawn(&'static mur_common::cli_backend::CliBackend),
}

impl RunnerBackend {
    /// The backend's name when it cannot run `spec`: a spec that restricts its
    /// tools or its read scope runs only on [`RunnerBackend::Llm`], the one
    /// backend whose tools MUR dispatches itself. `None` = this backend may run it.
    pub(crate) fn confinement_refusal(&self, spec: &TaskSpec) -> Option<&'static str> {
        if spec.tool_allowlist.is_none() && spec.consult_scope.is_none() {
            return None;
        }
        self.non_confining_name()
    }

    /// The backend's name unless it is [`RunnerBackend::Llm`], the only one
    /// that can confine a turn's tools and read scope. The consult handler
    /// asks this before it reads anything (§D3.0); `run_sync` asks it again
    /// through [`Self::confinement_refusal`] (R9).
    pub(crate) fn non_confining_name(&self) -> Option<&'static str> {
        match self {
            RunnerBackend::Llm(_) => None,
            RunnerBackend::CliSpawn(b) => Some(b.key),
            RunnerBackend::StubEcho => Some("stub-echo"),
            RunnerBackend::StubSlow => Some("stub-slow"),
            RunnerBackend::Misconfigured(_) => Some("misconfigured"),
        }
    }
}

/// Cap on task-state entries retained in memory. Oldest entries are evicted
/// when this limit is exceeded so long-lived agents don't leak unboundedly.
const MAX_REGISTRY_ENTRIES: usize = 1_024;

/// Cap on chat threads retained for multi-turn memory (LRU-evicted) so a
/// long-lived agent serving many conversations doesn't leak unboundedly.
const MAX_CONVERSATIONS: usize = 256;
/// Cap on channel-keyed conversations (at-mention §3.4), separate from
/// [`MAX_CONVERSATIONS`]: its own LRU, its own directory, its own sweep.
const MAX_CHANNEL_CONVERSATIONS: usize = 256;
/// Hard ceiling on stored messages per conversation, kept only so a pathological
/// stream of empty turns cannot grow the vector without bound. The real limit is
/// [`CONV_BUDGET_DIVISOR`] below — a turn count says nothing about how much
/// context the turns occupy (issue #1200). Applied in whole turns (see
/// `remember`), so the history always starts on a `user` message (Anthropic
/// requires that).
const MAX_CONV_MESSAGES: usize = 400;

/// Characters per token, for sizing stored history against a token budget.
/// Deliberately crude: the alternative is tokenizing every stored turn on every
/// send, and the budget leaves enough headroom that a 25% error costs nothing.
const CHARS_PER_TOKEN_ESTIMATE: usize = 4;

/// Share of the model's context window that stored history may occupy: the
/// window also has to hold the system prompt, injected skills, the tool
/// inventory, this turn's tool traffic and the reply, so history gets a quarter.
const CONV_BUDGET_DIVISOR: u64 = 4;

/// History budget when the model's context window is unknown — an unregistered
/// model, or a registry entry the catalog never carried a window for. Sized for
/// the smallest window still in common use (32k) under the same quarter share.
const DEFAULT_CONV_BUDGET_TOKENS: u64 = 8_000;

/// Where a turn's approval prompt goes, and whether anyone there can answer it.
///
/// The bool is the half that matters: a one-shot `mur agent send` receives
/// deltas and step events perfectly well, so the sink alone cannot tell it from
/// a murmur TUI with a human watching.
pub(crate) type ApprovalSink = (tokio::sync::mpsc::Sender<serde_json::Value>, bool);

/// Turn id → canonical root of that turn's open track. The reviewer's
/// eligibility is judged against it (spec §4 rule 6); absent = no track.
pub(crate) type TrackRoots = Arc<Mutex<HashMap<String, std::path::PathBuf>>>;

/// Task ids whose tool approvals must not be remembered (#1783).
pub(crate) type OneShotApprovals = Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>;

/// #2175: the turn flags `on_prompt_submit` raised, per turn task id, for
/// that turn's `pre_tool_use` gate (B0 rule 4). Cleared with the turn's sinks.
pub(crate) type TurnFlags = Arc<std::sync::Mutex<HashMap<String, Vec<String>>>>;

/// #2150: task ids of `channel/delegate` turns — one step of a fleet run.
/// An `Ask` call nobody can approve is refused to the model as a withdrawn
/// tool instead of ending the turn, so the step keeps the deliverable the
/// model was about to finish. Cleared with the turn's sinks.
pub(crate) type DelegatedTurns = Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>;

/// #2175: the untrusted wrappers `on_prompt_submit` returned, per turn task
/// id, waiting to be placed before that turn's message. Taken once.
pub(crate) type PendingWrappers =
    Arc<std::sync::Mutex<HashMap<String, Vec<crate::hooks::UntrustedWrapper>>>>;

/// A caller's `TaskSpec.cwd` the runtime could not adopt for one turn.
#[derive(Debug, Clone)]
pub(super) struct RefusedCwd {
    pub requested: std::path::PathBuf,
    pub actual: std::path::PathBuf,
    pub why: crate::tools::cwd_denial::CwdDenial,
}

pub struct TaskRunner {
    backend: RunnerBackend,
    /// Recent tasks' state, `contextId` and last-change time (bounded by
    /// `MAX_REGISTRY_ENTRIES`).
    registry: Arc<task_registry::TaskRegistry>,
    cancel_signals: Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>,
    telemetry: Option<mpsc::Sender<Event>>,
    /// Provider id stamped on `Event::LlmCall` (`gen_ai.provider.name`).
    /// `None` reports `"unknown"` rather than naming a provider that was
    /// never in use.
    telemetry_provider: Option<String>,
    system_prompt: Option<String>,
    last_activity_at: Arc<AtomicI64>,
    skills: Option<Arc<RuntimeSkills>>,
    skills_cfg: SkillsConfig,
    memory_cfg: mur_common::config::MemoryConfig,
    recently_fired: Mutex<VecDeque<(u64, String)>>,
    turn_counter: AtomicU64,
    cumulative_input_tokens: AtomicU64,
    /// Runner-lifetime output twin of the above; `Task.usage` reads per-turn ledgers.
    cumulative_output_tokens: AtomicU64,
    live_task_ids: live_task_ids::LiveTaskIds,
    /// History and artifacts per recent task id, for the v1 `Task` shape.
    task_contents: task_contents::TaskContentsStore,
    /// Input-token count of the most recent single LLM call. Approximates the
    /// current context window fill, unlike the cumulative total. Read by the
    /// `token_usage` closure to populate `context_tokens` in per-turn usage JSON
    /// so the CLI glass-box bar can show a live context gauge.
    last_input_tokens: AtomicU64,
    /// True when the most recent LLM response of the current turn was cut off
    /// at the provider's max_tokens ceiling (`StopReason::MaxTokens`). Read by
    /// the `token_usage` closure to add `"truncated": true` to `Task.usage`;
    /// reset at the start of each `run_sync_inner` turn. Overlapping turns on
    /// one runner can race it (advisory only; not used for spend).
    last_turn_truncated: AtomicBool,
    hook_chain: Option<Arc<HookChain>>,
    hook_ctx: Option<HookCtx>,
    hook_cancel: Option<CancellationToken>,
    pending_approvals: Option<HitlApprovals>,
    /// One-time shim tickets for CLI-spawn turns (`hitl::shim_ticket`).
    shim_trust: crate::hitl::shim_ticket::ShimTrust,
    /// #2085: headless turns that chose to wait for an approval, and the
    /// calls they are waiting on (`hitl/pending`).
    parking: crate::hitl::parked::Parking,
    /// P3: settled chat-gate decisions (gate B memory). `None` = ask every time.
    decision_store: Option<Arc<dyn crate::hitl::store::DecisionStore>>,
    /// The agent's own name, for `chat_action_hash`. Empty until the supervisor
    /// sets it; an empty name still hashes, it just never matches another agent.
    agent_name: String,
    notifier: Option<tokio::sync::mpsc::Sender<serde_json::Value>>,
    /// Per-turn client notifiers keyed by task id, registered by `message/send`
    /// so a tool-approval prompt is routed to the connection that issued the
    /// turn instead of broadcast to every client. Falls back to `notifier`.
    ///
    /// The flag is whether that connection can actually answer an approval
    /// prompt. A one-shot `mur agent send` supplies a sink like any other
    /// client — deltas and step events reach it fine — but nobody is reading
    /// for a `y`. Without this the gate could not tell the two apart and waited
    /// the full `hitl.timeout_secs` for an answer that was never coming.
    client_notifiers: Arc<tokio::sync::Mutex<HashMap<String, ApprovalSink>>>,
    /// Who may answer an approval for a task, as distinct from who is
    /// watching it. Same connection for an in-process turn; different ones
    /// for a CLI-spawn turn, where the shim can answer but the audience is
    /// whoever ran `mur agent send`.
    approval_sinks: Arc<tokio::sync::Mutex<HashMap<String, ApprovalSink>>>,
    /// Tasks whose approvals are one-shot: gate B neither answers them from
    /// the decision store nor records into it (#1783). Keyed by turn task id,
    /// cleared with the turn's sinks.
    one_shot_approvals: OneShotApprovals,
    /// #2175: see [`TurnFlags`].
    turn_flags: TurnFlags,
    /// #2150: see [`DelegatedTurns`].
    delegated_turns: DelegatedTurns,
    /// #2581: refused `Destructive` calls per turn, inherited along the
    /// conversation. Outlives the turn on purpose.
    denial_ledger: denial_ledger::DenialLedger,
    terminals: crate::tools::guarded::SharedTerminals,
    /// #2175: see [`PendingWrappers`].
    pending_wrappers: PendingWrappers,
    /// Per-turn steering channels keyed by task id. A running agentic loop
    /// holds the receiver; `turn/steer` pushes a user interjection here and the
    /// loop picks it up at the next iteration boundary.
    steering: Arc<tokio::sync::Mutex<HashMap<String, tokio::sync::mpsc::Sender<String>>>>,
    hitl_timeout_secs: u32,
    /// Layer-3 intent check (`hitl.intent_check`); raises tiers only.
    intent: Option<Arc<crate::hitl::intent::IntentChecker>>,
    /// B1 sandbox enforcing? `false` refuses every `Ask` tool (D2 / D2b).
    sandbox_enforcing: bool,
    /// The two scopes this process can see — `config.yaml limits:` and the
    /// agent's own `profile.yaml limits:` — resolved per turn in `bounds_for`.
    limits: (
        mur_common::limits::Limits,
        Option<mur_common::limits::Limits>,
    ),
    iteration_ceiling: u32,
    /// How far this agent carries a turn before handing back (issue #001).
    /// Strict by default; only a profile that says `autonomy: continue` gets
    /// the nudge.
    autonomy: mur_common::hitl::Autonomy,
    /// The tool set, in name order; written only by [`Self::set_tools`], whole,
    /// at build time and by the per-turn MCP refresh (`mcp_refresh`). Readers
    /// take a snapshot ([`Self::tools`]), never a lock held across a call.
    tools: std::sync::RwLock<Arc<Vec<Arc<dyn crate::tools::ToolExecutor>>>>,
    /// Re-lists a hot-reloaded MCP server at turn start. `None`: no MCP
    /// servers, or a stub runner.
    mcp_refresh: Option<Arc<crate::tools::refresh::McpRefresh>>,
    tools_policy: Vec<mur_common::agent::ToolRule>,
    socket_path: Option<std::path::PathBuf>,
    /// Credentials the user handed the agent. Names go into the system prompt;
    /// values are masked out of every tool result. `None` = no vault (stubs).
    secrets: Option<Arc<crate::secrets::SecretVault>>,
    /// Per-agent scratch dir named in the output-locations rule. `None` =
    /// not granted (or a stub), so the prompt omits the scratch line.
    scratch_dir: Option<std::path::PathBuf>,
    /// The bash job table (spec D3/D8), so the loop can end a task's jobs on
    /// an unattended stop or a cancel, and the supervisor every job at exit.
    bash_jobs: Option<Arc<crate::tools::bash_jobs::JobTable>>,
    /// Per-agent effort for this agent's own turns. `None` = the API default.
    /// Mechanical internal calls override it downward regardless (see
    /// `graceful_exit`).
    ///
    /// Interior-mutable because murmur's `/effort` changes it on a RUNNING
    /// agent through the `effort/set` A2A method, and the runner is shared as
    /// `Arc<TaskRunner>`. Unlike a model swap this needs no reconstruction:
    /// effort is a per-call parameter, so the next request picks it up.
    ///
    /// Deliberately stores what was ASKED FOR, not a narrowed value. Narrowing
    /// to what a model accepts happens at the wire, in each client — see
    /// `mur_common::llm::supported_effort`, whose doc records that split. A
    /// second narrowing here would be a second derivation of one rule.
    effort: std::sync::RwLock<Option<mur_common::llm::Effort>>,
    /// Hot-reloaded `profile.yaml` / `config.yaml limits:`. Set once by the
    /// supervisor after the runner is built; unset (tests, stubs) means the
    /// builder's `limits` / `autonomy` are what every turn reads.
    live: std::sync::OnceLock<Arc<crate::live_profile::LiveSettings>>,
    /// This boot's `--no-hitl`; set once by the supervisor before any
    /// transport starts. Unset = every ask reaches a human as before.
    startup_waiver: std::sync::OnceLock<mur_common::hitl::startup_waiver::StartupWaiver>,
    /// Multi-turn chat memory keyed by `context.task_id` (see `ConversationStore`).
    conversations: Mutex<ConversationStore>,
    /// Channel-keyed memory + locks (at-mention §3.4); `None` = not served.
    channel_conversations: Option<channel_conversation::ChannelConversations>,
    /// The session cwd shared with bash and the file tools, plus the roots a
    /// caller-supplied `TaskSpec.cwd` may move it to. `None` for runners built
    /// without tools (stubs, most tests): no cwd line in the prompt.
    session_cwd: Option<(crate::tools::fs_policy::SessionCwd, Vec<String>)>,
    /// The agent's retrieval routes (`turn_retrieve.rs`); `None` = not asked.
    retrieve_routes: Option<crate::hooks::builder::RetrieveRoutes>,
    /// Open per-turn tracks keyed by turn id (`turn_track.rs`). Opened before
    /// the prompt is assembled, closed by `settle_turn` — or swept by the
    /// run wrapper when the turn ends any other way.
    turn_tracks: Mutex<HashMap<String, turn_track::OpenTrack>>,
    /// Canonical roots of the open tracks, readable by the gate.
    track_roots: TrackRoots,
    /// Reviewer-eligible calls by `hitl_id`, shared with `hitl/shadow_verdict`.
    reviewer_registry: Arc<crate::hitl::reviewer_registry::ReviewerRegistry>,
    releases: Arc<crate::hitl::release_map::ReleaseMap>,
    release_store: std::sync::OnceLock<Arc<crate::hitl::store::ChannelDecisionStore>>,
    /// Turns whose caller-supplied cwd was refused, with why. Read by the
    /// system prompt (so the model knows it is NOT in the user's project) and
    /// by the reply footer (so the user sees the command that fixes it).
    /// Cleared when the turn's reply is built; bounded by turn lifetime.
    refused_cwd: Mutex<HashMap<String, RefusedCwd>>,
    /// Turn → its MCP hot-reload notices, for the reply footer (`mcp_reload`).
    mcp_notices: Mutex<HashMap<String, mcp_reload::McpNotices>>,
    /// Turn → the ledger of a loop that is about to fail (#2071). The loop
    /// drops its ledger on every `Err` return, which is exactly the turn
    /// whose actions the next turn most needs; the loop parks a copy here
    /// before returning, and the run wrapper takes it to remember the turn.
    partial_ledgers: Mutex<HashMap<String, crate::turn_ledger::TurnLedger>>,
    /// Turn → the reply text `settle_turn` was handed, before the settlement
    /// card. A channel turn remembers it as its provisional tail (§3.4).
    pre_settlement: Mutex<HashMap<String, String>>,
    /// Reads the working project's `AGENTS.md` / `CLAUDE.md` into the prompt,
    /// through the same entitlement gate as `read_file`. `None` (stubs, tests)
    /// or no `session_cwd` means no block.
    project_instructions: Option<crate::project_instructions::ProjectInstructions>,
    /// Set by `begin_drain()` during graceful shutdown. When true, `run_sync_inner`
    /// rejects new turns immediately with a transient failure so in-flight work
    /// can finish before transports are torn down.
    draining: Arc<AtomicBool>,
}

/// Diagnostic ceiling on agentic-loop iterations (spec §6). Not a setting:
/// it exists so a runaway bug becomes a stop with a reason instead of a hang.
/// Bounds that a user configures are `deadline` and `stuck` (`mur limits`).
pub const ITERATION_CEILING: u32 = 10_000;

/// Rolling-window size for doom-loop detection: the last N tool-call
/// fingerprints are retained.
const LOOP_WINDOW: usize = 8;

/// Number of identical tool-call fingerprints within the rolling window that
/// trips the doom-loop guard.
const LOOP_REPEAT_THRESHOLD: usize = 3;

/// Max number of times a single turn retries an `LlmError::RateLimit` (HTTP
/// 429) before giving up and propagating the error. Separate from the
/// empty-stream retry's own attempt counter.
const MAX_RATE_LIMIT_RETRIES: u8 = 3;

/// Base delay for the rate-limit backoff: attempt N sleeps
/// `RATE_LIMIT_BACKOFF_BASE * 2^N` (1-indexed attempts give 2s, 4s, 8s, ...).
const RATE_LIMIT_BACKOFF_BASE: std::time::Duration = std::time::Duration::from_secs(1);

/// Why the agentic loop stopped short of a natural end-turn. Carried out of the
/// loop into the task's `usage` JSON so callers can tell a clean completion from
/// a budget-truncated one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopStop {
    /// `ITERATION_CEILING` — a runaway, not a budget.
    IterationCeiling,
    LoopDetected,
    Deadline,
    Stuck,
    /// The model kept calling a tool that was withdrawn this turn. Every such
    /// call is refused without running anything, so further iterations cannot
    /// make progress — and the doom-loop detector will not catch it quickly,
    /// because it fingerprints (tool, ARGS, result) and a model that varies
    /// its arguments produces a fresh fingerprint each time. That is how a
    /// withdrawn `bash` still burned 54 iterations on 2026-09-13.
    ToolWithdrawn,
}

impl LoopStop {
    fn as_str(self) -> &'static str {
        match self {
            LoopStop::IterationCeiling => "iteration_ceiling",
            LoopStop::LoopDetected => "loop_detected",
            LoopStop::Deadline => "deadline",
            LoopStop::Stuck => "stuck",
            LoopStop::ToolWithdrawn => "tool_withdrawn",
        }
    }
}

/// An early, graceful termination of the agentic loop: which budget tripped and
/// how many iterations had completed. `None` (no `LoopExit`) means the model
/// ended the turn naturally.
#[derive(Debug, Clone, Copy)]
struct LoopExit {
    reason: LoopStop,
    iterations: u32,
}

pub struct AsyncTaskHandle {
    id: String,
    done: oneshot::Receiver<TaskOutcome>,
}

impl AsyncTaskHandle {
    pub fn task_id(&self) -> &str {
        &self.id
    }

    pub async fn await_completion(self) -> TaskOutcome {
        self.done.await.unwrap_or_else(|_| {
            TaskOutcome::Failed(Task {
                id: self.id,
                artifacts: None,
                state: TaskState::Failed,
                messages: vec![],
                created_at: chrono::Utc::now().to_rfc3339(),
                completed_at: None,
                error: None,
                usage: None,
            })
        })
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod call_policy_tests;

#[cfg(test)]
mod step_tests {
    use super::{STEP_MAX_BYTES, cap_step_output, step_notification};

    #[test]
    fn notification_has_jsonrpc_envelope_and_method() {
        let n = step_notification("step/started", serde_json::json!({ "step_id": "s1" }));
        assert_eq!(n["jsonrpc"], "2.0");
        assert_eq!(n["method"], "step/started");
        assert_eq!(n["params"]["step_id"], "s1");
    }

    #[test]
    fn cap_step_output_short_unchanged() {
        let (out, truncated, full_len) = cap_step_output("hello");
        assert_eq!(out, "hello");
        assert!(!truncated);
        assert_eq!(full_len, 5);
    }

    #[test]
    fn cap_step_output_long_is_truncated() {
        let big = "é".repeat(STEP_MAX_BYTES); // 2 bytes/char → over the cap
        let (out, truncated, full_len) = cap_step_output(&big);
        assert!(truncated);
        assert_eq!(full_len, big.len());
        assert!(out.is_char_boundary(out.len())); // never split a char
    }
}

#[cfg(test)]
mod deny_message_tests;

#[cfg(test)]
mod tool_policy_tests {
    use super::{approval_risk, effective_tool_policy};
    use mur_common::agent::{ToolPolicy, ToolRule};

    fn rule(pattern: &str, policy: ToolPolicy) -> ToolRule {
        ToolRule {
            pattern: pattern.into(),
            policy,
            risk: Default::default(),
            bypass_builtin_tier_floor: Default::default(),
        }
    }

    /// The fix: with no rule, `recall` runs instead of parking for
    /// `hitl.timeout_secs` on a path where nothing can approve.
    #[test]
    fn recall_defaults_to_allow() {
        assert_eq!(effective_tool_policy(&[], "recall"), ToolPolicy::Allow);
    }

    /// The guard that matters. An exemption sets a DEFAULT; an operator's
    /// explicit rule must still decide. Written at the call site because the
    /// earlier inline form compiled fine with this half deleted.
    #[test]
    fn an_explicit_rule_beats_the_exemption() {
        assert_eq!(
            effective_tool_policy(&[rule("recall", ToolPolicy::Deny)], "recall"),
            ToolPolicy::Deny
        );
        assert_eq!(
            effective_tool_policy(&[rule("rec*", ToolPolicy::Deny)], "recall"),
            ToolPolicy::Deny,
            "a wildcard rule counts as explicit too"
        );
    }

    /// Control: everything else stays fail-closed. If this flips, the
    /// exemption has leaked into a general "allow unknown tools".
    #[test]
    fn unknown_tools_still_ask() {
        for name in [
            "bash",
            "remember",
            "fleet_run",
            "parallel_jobs",
            "recall_all",
        ] {
            assert_eq!(
                effective_tool_policy(&[], name),
                ToolPolicy::Ask,
                "{name} must stay gated"
            );
        }
    }

    #[test]
    fn suggest_replies_is_still_exempt() {
        assert_eq!(
            effective_tool_policy(&[], "suggest_replies"),
            ToolPolicy::Allow
        );
    }

    fn risky(pattern: &str, policy: ToolPolicy, risk: RiskTier) -> ToolRule {
        ToolRule {
            pattern: pattern.into(),
            policy,
            risk: Some(risk),
            bypass_builtin_tier_floor: Default::default(),
        }
    }

    use mur_common::hitl::RiskTier;

    /// #1600: `allow` + a declared tier above Write asks first.
    #[test]
    fn allow_with_destructive_risk_asks() {
        let rules = [risky("drop_db", ToolPolicy::Allow, RiskTier::Destructive)];
        assert_eq!(effective_tool_policy(&rules, "drop_db"), ToolPolicy::Ask);
    }

    #[test]
    fn allow_with_risk_at_or_below_write_still_runs() {
        for tier in [RiskTier::Read, RiskTier::Write] {
            let rules = [risky("edit_file", ToolPolicy::Allow, tier)];
            assert_eq!(
                effective_tool_policy(&rules, "edit_file"),
                ToolPolicy::Allow,
                "{tier:?} must not add a prompt"
            );
        }
    }

    #[test]
    fn deny_still_wins_over_a_low_risk() {
        let rules = [risky("bash", ToolPolicy::Deny, RiskTier::Read)];
        assert_eq!(effective_tool_policy(&rules, "bash"), ToolPolicy::Deny);
    }

    /// The #1599 detour: a wildcard `allow` cannot carry a destructive tool
    /// past the gate, and a narrower `allow` without `risk:` does not shed it.
    #[test]
    fn wildcard_allow_with_destructive_risk_asks() {
        let rules = [
            risky("mcp__browser__*", ToolPolicy::Allow, RiskTier::Destructive),
            rule("mcp__browser__evaluate", ToolPolicy::Allow),
        ];
        for name in ["mcp__browser__navigate", "mcp__browser__evaluate"] {
            assert_eq!(
                effective_tool_policy(&rules, name),
                ToolPolicy::Ask,
                "{name}"
            );
        }
    }

    /// #1786: a wildcard `allow` with no `risk:` must not carry an acting
    /// browser tool past the gate. The built-in tier (NetworkEgress for
    /// acting tools, Privileged for cookie export) is a floor the rule cannot
    /// silently lower; observers stay allowed.
    #[test]
    fn riskless_wildcard_allow_still_asks_for_acting_browser_tools() {
        let rules = [rule("mcp__browser__*", ToolPolicy::Allow)];
        for name in [
            "mcp__browser__browser_click",
            "mcp__browser__browser_navigate",
            "mcp__browser__browser_evaluate",
            "mcp__browser__browser_storage_state",
        ] {
            assert_eq!(
                effective_tool_policy(&rules, name),
                ToolPolicy::Ask,
                "{name}"
            );
        }
        for name in [
            "mcp__browser__browser_snapshot",
            "mcp__browser__browser_verify_text_visible",
        ] {
            assert_eq!(
                effective_tool_policy(&rules, name),
                ToolPolicy::Allow,
                "{name} only observes"
            );
        }
    }

    /// #1786: the waiver is per rule and explicit. The deciding rule's
    /// `bypass_builtin_tier_floor` lets an acting browser tool through; a
    /// waiver on a broader, non-deciding rule does not, and it never lowers
    /// a declared `risk:`.
    #[test]
    fn bypass_builtin_tier_floor_is_per_rule_and_never_lowers_risk() {
        let click = "mcp__browser__browser_click";
        let mut waived = rule(click, ToolPolicy::Allow);
        waived.bypass_builtin_tier_floor = mur_common::hitl::floor_waiver::FloorWaiver::All;
        assert_eq!(
            effective_tool_policy(std::slice::from_ref(&waived), click),
            ToolPolicy::Allow
        );

        // A glob never carries the waiver: one line must not release a
        // whole browser server.
        let mut glob = rule("mcp__browser__*", ToolPolicy::Allow);
        glob.bypass_builtin_tier_floor = mur_common::hitl::floor_waiver::FloorWaiver::All;
        assert_eq!(
            effective_tool_policy(std::slice::from_ref(&glob), click),
            ToolPolicy::Ask
        );

        let mut broad = rule("mcp__*", ToolPolicy::Allow);
        broad.bypass_builtin_tier_floor = mur_common::hitl::floor_waiver::FloorWaiver::All;
        let rules = [rule("mcp__browser__*", ToolPolicy::Allow), broad];
        assert_eq!(effective_tool_policy(&rules, click), ToolPolicy::Ask);

        let mut risky = rule(click, ToolPolicy::Allow);
        risky.bypass_builtin_tier_floor = mur_common::hitl::floor_waiver::FloorWaiver::All;
        risky.risk = Some(mur_common::hitl::RiskTier::NetworkEgress);
        assert_eq!(effective_tool_policy(&[risky], click), ToolPolicy::Ask);
    }

    /// #1786: a call that asks because of its built-in tier carries that
    /// tier on the prompt, so no client shows or session-grants it as a write.
    #[test]
    fn approval_prompt_carries_the_higher_of_declared_and_builtin() {
        use mur_common::hitl::RiskTier;
        let glob = [rule("mcp__browser__*", ToolPolicy::Allow)];
        assert_eq!(
            approval_risk(&glob, "mcp__browser__browser_click", None),
            Some(RiskTier::NetworkEgress)
        );
        assert_eq!(
            approval_risk(&glob, "mcp__browser__browser_storage_state", None),
            Some(RiskTier::Privileged)
        );
        let mut destructive = rule("mcp__browser__*", ToolPolicy::Ask);
        destructive.risk = Some(RiskTier::Destructive);
        assert_eq!(
            approval_risk(&[destructive], "mcp__browser__browser_click", None),
            Some(RiskTier::Destructive)
        );
        assert_eq!(approval_risk(&glob, "edit_file", None), None);
    }

    /// #1814 on top of #1786: a `bash: allow` call that asks because of its
    /// command carries the command's tier, so no client can session-grant a
    /// `git push` as a plain write; a command under the ceiling adds nothing.
    #[test]
    fn approval_prompt_carries_the_bash_command_tier() {
        let bash = [rule("bash", ToolPolicy::Allow)];
        let push = serde_json::json!({ "command": "git push origin main" });
        let tier = approval_risk(&bash, "bash", Some(&push));
        assert!(
            tier.is_some_and(|t| !mur_common::hitl::tier_may_be_granted(t)),
            "git push must reach the client above the grant ceiling, got {tier:?}"
        );
        let ls = serde_json::json!({ "command": "ls -la" });
        assert_eq!(approval_risk(&bash, "bash", Some(&ls)), None);
    }

    /// An exemption only fills in for a missing rule; a risk-declaring rule
    /// is explicit, so it lifts an exempt tool too.
    #[test]
    fn declared_risk_lifts_an_exempt_tool() {
        let rules = [risky("recall", ToolPolicy::Allow, RiskTier::Privileged)];
        assert_eq!(effective_tool_policy(&rules, "recall"), ToolPolicy::Ask);
    }
}

#[cfg(test)]
#[path = "approver_tests.rs"]
mod approver_tests;
