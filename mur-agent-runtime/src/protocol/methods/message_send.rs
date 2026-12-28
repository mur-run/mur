//! message/send handler.

use crate::llm::RequestIntent;
use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};
use crate::protocol::methods::stream_v1::V1Stream;
use crate::protocol::methods::stream_v1_sink::V1Sink;
use crate::task_runner::task_subscribers::TaskEvent;
use crate::task_runner::{EndedTurn, TaskOutcome, TaskRunner, TaskSpec};
use crate::telemetry_writer::Event;
use async_trait::async_trait;
use mur_common::a2a::Message;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::mpsc;

/// Buffer of the LLM-token → notification forwarding channel. Bounded; overflow
/// is lossy (a dropped delta beats stalling generation on a slow client).
const STREAM_DELTA_CAP: usize = 256;

/// Buffer for per-turn steering messages (user interjections sent mid-loop).
const STEER_CAP: usize = 16;

pub struct MessageSendHandler {
    runner: Arc<TaskRunner>,
    /// Per-window `/model` / `/effort`, looked up by `params.session_id`.
    sessions: Option<Arc<crate::protocol::methods::session_overrides::SessionOverrides>>,
    progress: Option<mpsc::Sender<Event>>,
    /// Socket notification channel. When present, LLM token deltas are streamed
    /// to connected clients as `message/delta` notifications as they generate.
    notifier: Option<mpsc::Sender<Value>>,
    /// `turn/heartbeat` cadence; the constant in production, shortened by tests.
    heartbeat_interval: std::time::Duration,
}

impl MessageSendHandler {
    pub fn new(runner: Arc<TaskRunner>) -> Self {
        Self {
            runner,
            sessions: None,
            progress: None,
            notifier: None,
            heartbeat_interval: crate::protocol::heartbeat::HEARTBEAT_INTERVAL,
        }
    }

    pub fn with_progress(runner: Arc<TaskRunner>, progress: mpsc::Sender<Event>) -> Self {
        Self {
            runner,
            sessions: None,
            progress: Some(progress),
            notifier: None,
            heartbeat_interval: crate::protocol::heartbeat::HEARTBEAT_INTERVAL,
        }
    }

    /// Run turns that name a `session_id` with that session's `/model` and
    /// `/effort`.
    pub fn with_sessions(
        mut self,
        sessions: Arc<crate::protocol::methods::session_overrides::SessionOverrides>,
    ) -> Self {
        self.sessions = Some(sessions);
        self
    }

    pub(crate) fn runner(&self) -> &TaskRunner {
        &self.runner
    }

    /// Stream token deltas over `notifier` (the socket notification channel).
    pub fn with_streaming(mut self, notifier: mpsc::Sender<Value>) -> Self {
        self.notifier = Some(notifier);
        self
    }

    async fn emit_progress(&self, task_id: &str, stage: &str, percent: Option<u8>) {
        if let Some(tx) = &self.progress {
            let _ = tx
                .send(Event::TaskProgress {
                    task_id: task_id.to_string(),
                    stage: stage.to_string(),
                    message: None,
                    percent,
                })
                .await;
        }
    }
    /// Shorten the beat so a test can see one inside its budget.
    #[cfg(test)]
    pub(crate) fn with_heartbeat_interval(mut self, every: std::time::Duration) -> Self {
        self.heartbeat_interval = every;
        self
    }
}

/// `params.limits.deadline_secs`, when the caller sent one. Negative or
/// non-integer values read as absent — the resolver then applies the scopes,
/// which is the safe direction (a bound, not none).
/// #2085: how long a headless caller will wait for a human to answer an
/// approval. Only meaningful with `can_approve: false`; zero or absent means
/// refuse at once (the #2087 behaviour).
/// The channel conversation a turn belongs to (`context.channel_id` +
/// `context.channel_seq` on the wire, at-mention §3.4). `channel_seq` is the
/// seq of this turn's user event in the channel log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelContext {
    pub channel_id: String,
    pub channel_seq: u64,
}

/// `context.channel_id` requires `context.channel_seq`; a `channel_seq`
/// without a `channel_id` is ignored (§3.4), so a caller that sends neither
/// sees no change.
pub(crate) fn parse_channel_context(p: &Value) -> Result<Option<ChannelContext>, HandlerError> {
    let ctx = p.get("context");
    // E1: who wrote a turn is read from its signature, never told.
    if ctx.is_some_and(|c| c.get("originator").is_some()) {
        return Err(HandlerError::InvalidParams(
            "context.originator is not accepted: the runtime classifies the turn by its signature"
                .into(),
        ));
    }
    let id = ctx
        .and_then(|c| c.get("channel_id"))
        .and_then(Value::as_str);
    let seq = ctx
        .and_then(|c| c.get("channel_seq"))
        .and_then(Value::as_u64);
    match (id, seq) {
        (Some(id), Some(seq)) => Ok(Some(ChannelContext {
            channel_id: id.to_string(),
            channel_seq: seq,
        })),
        (Some(_), None) => Err(HandlerError::InvalidParams(
            "context.channel_id requires context.channel_seq".into(),
        )),
        _ => Ok(None),
    }
}

pub(crate) fn wait_approval(p: &Value) -> Option<std::time::Duration> {
    p.get(mur_common::hitl::WAIT_APPROVAL_PARAM)
        .and_then(|v| v.as_u64())
        .filter(|s| *s > 0)
        .map(std::time::Duration::from_secs)
}

/// `params.context.cwd`: the caller's working directory for this turn. Read
/// as-is; `adopt_cwd` decides whether to use it (absolute, an existing
/// directory, inside the agent's entitlements) and records why when it does
/// not. A repo root it adopts is what opens the turn's track. Absent → `None`.
pub(crate) fn caller_cwd(p: &Value) -> Option<std::path::PathBuf> {
    p.get("context")
        .and_then(|c| c.get("cwd"))
        .and_then(|v| v.as_str())
        .map(std::path::PathBuf::from)
}

pub(crate) fn caller_deadline_secs(p: &Value) -> Option<u64> {
    p.get("limits")
        .and_then(|l| l.get("deadline_secs"))
        .and_then(|v| v.as_u64())
}

/// `params.needs`: the tools the brief declares it requires (a fleet's
/// `needs:`). Absent → empty → no preflight.
pub(crate) fn declared_needs(p: &Value) -> Vec<String> {
    p.get("needs")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// The error code of a task the dispatch preflight refused before it started.
const CANNOT_START: &str = "cannot_start";

/// A task that never started (spec §3.8): the input, a terminal Failed
/// state, and the reason as a non-recoverable error — no model call, no
/// tool, no settlement to draw.
pub(crate) fn failed_task_before_start(
    task_id: Option<String>,
    input: Message,
    code: &str,
    message: &str,
) -> mur_common::a2a::Task {
    let now = chrono::Utc::now().to_rfc3339();
    mur_common::a2a::Task {
        id: task_id.unwrap_or_else(|| format!("task-{}", uuid::Uuid::now_v7())),
        state: mur_common::a2a::TaskState::Failed,
        messages: vec![input],
        created_at: now.clone(),
        completed_at: Some(now),
        error: Some(mur_common::a2a::TaskError {
            code: code.to_string(),
            message: message.to_string(),
            recoverable: false,
            details: None,
        }),
        usage: None,
        artifacts: None,
    }
}

/// The dispatch preflight (spec §3.8): the first declared need this runtime
/// cannot offer, phrased as the grant command.
pub(crate) fn preflight_missing(agent: &str, missing: &[String]) -> Option<String> {
    missing.first().map(|tool| {
        format!("cannot start: {agent} has no {tool} — mur agent perm tool-allow {agent} {tool}")
    })
}

#[async_trait]
impl MethodHandler for MessageSendHandler {
    async fn handle(
        &self,
        params: Option<Value>,
        ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        let p = params.ok_or_else(|| HandlerError::InvalidParams("missing params".into()))?;
        if ctx.wire == mur_common::WireVersion::V1 {
            return self.send_v1(p, ctx).await;
        }
        let turn = self.run_turn(p, ctx, None).await?;
        serde_json::to_value(turn.outcome.task()).map_err(|e| HandlerError::Internal(e.to_string()))
    }
}

impl MessageSendHandler {
    /// v1 `SendMessage`: the result is `{"task": Task}`, the full v1 `Task`
    /// (spec: a `SendMessageResponse` holds `task` or `message`; a turn here
    /// always has a task). `message/delta` still streams on this method, as
    /// it always has; only the final result changes shape.
    async fn send_v1(&self, mut p: Value, ctx: &RequestContext) -> Result<Value, HandlerError> {
        crate::protocol::methods::stream_v1::normalize_message(&mut p);
        let context_id = p
            .pointer("/context/task_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let turn = self.run_turn(p, ctx, None).await?;
        Ok(json!({ "task": v1_task_of(&self.runner, &turn, context_id) }))
    }
}

/// The full v1 `Task` of a turn that just returned. A turn that ran reads its
/// record; one refused before it was registered has none (any record under
/// its id is another turn's), so it is built from its own task alone.
fn v1_task_of(runner: &TaskRunner, turn: &EndedTurn<'_>, context_id: Option<String>) -> Value {
    use crate::protocol::v1_task::{V1TaskView, to_v1_task_full};
    let (task, ran) = (turn.outcome.task(), turn.outcome.was_registered());
    let record = runner
        .get_record(&task.id)
        .filter(|_| ran)
        .unwrap_or_else(|| crate::task_runner::TaskRecord {
            state: task.state.clone(),
            context_id: context_id.unwrap_or_else(|| task.id.clone()),
            updated_at: chrono::Utc::now(),
            turn: 0,
        });
    let usage = ran
        .then(|| runner.get_usage(&task.id))
        .flatten()
        .or_else(|| task.usage.clone());
    to_v1_task_full(&task.id, &record, Some(task), usage, V1TaskView::FULL)
}

impl MessageSendHandler {
    /// One turn, start to end. `v1` set means the caller asked for a v1
    /// stream (`SendStreamingMessage`): its frames replace `message/delta`
    /// on this connection, and its notifications are folded or dropped
    /// (see [`V1Sink`]).
    pub(crate) async fn run_turn(
        &self,
        p: Value,
        ctx: &RequestContext,
        v1_request_id: Option<Value>,
    ) -> Result<EndedTurn<'_>, HandlerError> {
        let message: Message = serde_json::from_value(p["message"].clone())
            .map_err(|e| HandlerError::InvalidParams(format!("message: {e}")))?;
        // Whether a human is reading this connection and can answer an approval
        // prompt. Absent means yes — every client that predates this field is
        // an interactive one, and defaulting the other way would make them all
        // start refusing gated tools. `mur agent send` passes false.
        let can_approve = p
            .get("can_approve")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        // #1783: `false` = this turn's approvals are asked every time and not
        // remembered. Absent means remembered, as every chat client expects.
        let remember_decisions = p
            .get(mur_common::hitl::REMEMBER_DECISIONS_PARAM)
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let context_task_id = p
            .get("context")
            .and_then(|c| c.get("task_id"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let channel = parse_channel_context(&p)?;
        // Caller-supplied id for this turn (distinct from `context.task_id`,
        // which threads multi-turn context). When present the runner honors it
        // so the client can cancel by an id it already holds.
        //
        // When absent we mint one HERE rather than letting `run_sync_inner`
        // mint it a layer down (#1299). The id is not just an identifier on
        // this path: the heartbeat, the HITL notifier registration and the
        // steering channel were all gated on it, so a caller that simply did
        // not send one — `mur agent send` does not — got no proof of life for
        // the whole turn and tripped the dial's 90 s liveness check while the
        // agent was healthy and thinking. Liveness must not depend on a caller
        // courtesy. Same shape and same `Uuid::now_v7()` as the runner's own
        // fallback, so the id a caller sees is unchanged.
        let turn_task_id = p
            .get("task_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("task-{}", uuid::Uuid::now_v7()));
        // Before anything keyed by the id is registered, until it is all gone.
        let live = self.runner.claim_task_id(&turn_task_id)?;
        let task_id = Some(turn_task_id.clone());
        let turn_context_id = context_task_id.clone();
        let v1 =
            v1_request_id.map(|rid| V1Stream::new(rid, &turn_task_id, turn_context_id.as_deref()));
        let output_artifact_path = p
            .get("output_artifact_path")
            .and_then(|v| v.as_str())
            .map(std::path::PathBuf::from);
        // The caller's working directory, sent on every turn by murmur so the
        // runtime — not the model's memory — owns where relative paths go.
        let cwd = caller_cwd(&p);
        // This window's own `/model` / `/effort`. A caller that says what it
        // expects is refused when that is not what is held, before any model
        // call: it resends its choice and replays the turn.
        let session_override = {
            use crate::protocol::methods::session_overrides::{expected, session_id};
            match (&self.sessions, session_id(&p)) {
                (Some(s), Some(sid)) => s
                    .for_turn_expecting(sid, expected(&p).as_ref())
                    .map_err(HandlerError::InvalidParams)?,
                _ => None,
            }
        };
        let spec = TaskSpec {
            cwd,
            input: message,
            context_task_id,
            task_id,
            // Direct message/send carries no fleet context — only channel/delegate
            // does, so fleet-scoped skills stay hidden on this path (fail-closed).
            active_fleet: None,
            active_team: None,
            // A live client is synchronously waiting on this reply — always
            // Interactive, never eligible for Smart cheap-model downgrade.
            intent: RequestIntent::Interactive,
            output_artifact_path,
            attended: can_approve,
            deadline_secs: caller_deadline_secs(&p),
            tool_allowlist: None,
            consult_scope: None,
            channel,
            session_override,
        };

        // Fail at dispatch, not after the budget (spec §3.8): a declared need
        // this runtime cannot offer ends the task before any model call.
        let missing = self.runner.missing_tools(&declared_needs(&p));
        if let Some(msg) = preflight_missing(self.runner.agent_name(), &missing) {
            // A v1 stream opens with the task even when it never starts
            // (spec 3.5.2); the dispatcher's terminal `statusUpdate` follows.
            if let Some(v) = &v1
                && let Some(n) = ctx.notifier.clone().or_else(|| self.notifier.clone())
            {
                let _ = n
                    .send(v.opening_as(&mur_common::a2a::TaskState::Failed))
                    .await;
            }
            return Ok(live.ended(TaskOutcome::Refused(failed_task_before_start(
                spec.task_id.clone(),
                spec.input,
                CANNOT_START,
                &msg,
            ))));
        }

        self.emit_progress("pending", "llm_reasoning", None).await;
        // Prefer the issuing connection's per-request sink (so deltas/HITL reach
        // ONLY this client); fall back to any baked-in notifier for transports
        // that don't route per-connection.
        let stream_notifier = ctx.notifier.clone().or_else(|| self.notifier.clone());
        // The connection's own queue, not a v1 sink in front of it: the sink
        // drops heartbeats, so only this queue sees its writer give up.
        let connection = stream_notifier.clone();
        // A v1 stream carries stream events only: every frame of this turn
        // goes through a sink that folds approval prompts into a
        // `statusUpdate` and drops the other notifications.
        let v1_sink = match (&v1, &stream_notifier) {
            (Some(v), Some(n)) => Some(V1Sink::new(n.clone(), v.clone())),
            _ => None,
        };
        let stream_notifier = match &v1_sink {
            Some(s) => Some(s.sender()),
            None => stream_notifier,
        };
        let outcome = match stream_notifier {
            Some(notifier) => {
                // #2712: before the turn can be moved, so a move to the
                // background knows whether there is a channel to write into.
                if spec.channel.is_some() {
                    self.runner.parking().note_channel(&turn_task_id);
                }
                // Route this turn's HITL approval prompts back to this same
                // connection (looked up by task id inside the runner).
                self.runner
                    .register_client_notifier(&turn_task_id, notifier.clone(), can_approve)
                    .await;
                // An attended turn whose client leaves without cancelling it
                // must not keep its approvals listed for the full background
                // wait: it is moved to the background with a short cap.
                let _client_gone = connection.filter(|_| can_approve).map(|conn| {
                    crate::hitl::client_gone::watch(
                        self.runner.parking(),
                        conn,
                        turn_task_id.clone(),
                    )
                });
                if !remember_decisions {
                    self.runner.mark_one_shot_approvals(&turn_task_id).await;
                }
                // An attended caller is asked directly; the window is for the
                // one that cannot answer but is willing to wait for someone who can.
                if !can_approve && let Some(wait) = wait_approval(&p) {
                    self.runner.open_approval_window(&turn_task_id, wait);
                }
                // Steering channel: only when this turn has a task id to address
                // it by. Without an id the sender would be immediately dropped,
                // leaving the agentic loop with a permanently-closed receiver.
                let steer_rx = {
                    let (steer_tx, steer_rx) = tokio::sync::mpsc::channel::<String>(STEER_CAP);
                    self.runner.register_steering(&turn_task_id, steer_tx).await;
                    Some(steer_rx)
                };
                // Forward each LLM token delta to the connected client as a
                // `message/delta` notification while the reply generates, stamped
                // with task_id/context_id so the client can correlate the turn.
                let (delta_tx, mut delta_rx) =
                    mpsc::channel::<crate::llm::StreamDelta>(STREAM_DELTA_CAP);
                let delta_task_id = Some(turn_task_id.clone());
                let delta_context_id = turn_context_id.clone();
                // Proof of life for the dialing side while this turn runs —
                // including through model inference, when no delta flows.
                // Unconditional, deliberately. This was a `.map()` over an
                // optional id, which is exactly how a healthy turn came to
                // emit no proof of life at all (#1299).
                let notifier_for_close = notifier.clone();
                let _beat = crate::protocol::heartbeat::spawn(
                    notifier.clone(),
                    turn_task_id.clone(),
                    self.heartbeat_interval,
                );
                // A v1 stream opens with the task itself (spec 3.5.2).
                if let Some(v) = &v1 {
                    let _ = notifier.send(v.opening()).await;
                }
                let mut v1_frames = v1.clone();
                // The approval park/resume states, for a v1 stream and for
                // `SubscribeToTask` listeners. Same task as the deltas, so
                // the two never reorder. Only a v1 stream holds the approval
                // prompt until its status frame is out: a legacy caller never
                // sees the state, and one that stops reading must not stall
                // the prompt behind its queued deltas.
                let mut state_rx = Some(
                    self.runner
                        .watch_task_state(&turn_task_id, v1_frames.is_some()),
                );
                // This forwarder publishes the task's events to subscribers
                // and, once dropped after the last delta, ends them.
                let relay = self.runner.relay_task_events(&turn_task_id);
                let forward = tokio::spawn(async move {
                    // Whether this caller still reads. A gone caller stops
                    // getting frames, but the loop keeps draining so the
                    // task's subscribers hear the rest of the turn.
                    let mut live = true;
                    loop {
                        // Deltas first: every delta queued before a park was
                        // produced before it, so it must reach the wire first.
                        // A closed delta channel ends the turn's forwarding.
                        let d = tokio::select! {
                            biased;
                            d = delta_rx.recv() => d,
                            Some((state, ack)) = async {
                                match state_rx.as_mut() {
                                    Some(rx) => rx.recv().await,
                                    None => std::future::pending().await,
                                }
                            } => {
                                relay.publish(TaskEvent::State(state.clone()));
                                if live && let Some(v) = &v1_frames {
                                    live = notifier.send(v.status(&state)).await.is_ok();
                                }
                                let _ = ack.send(());
                                continue;
                            }
                        };
                        let Some(d) = d else { break };
                        relay.publish(TaskEvent::Delta(d.clone()));
                        if !live {
                            continue;
                        }
                        let frame = match v1_frames.as_mut() {
                            Some(v) => v.delta(&d),
                            None => {
                                let mut delta_params =
                                    json!({ "text": d.text, "thinking": d.thinking });
                                if let Some(t) = &delta_task_id {
                                    delta_params["task_id"] = json!(t);
                                }
                                if let Some(c) = &delta_context_id {
                                    delta_params["context_id"] = json!(c);
                                }
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "message/delta",
                                    "params": delta_params,
                                })
                            }
                        };
                        live = notifier.send(frame).await.is_ok();
                    }
                    drop(relay);
                    v1_frames
                });
                let outcome = self
                    .runner
                    .run_sync_streaming(spec, delta_tx, steer_rx)
                    .await;
                // Close every artifact the stream opened before the terminal
                // frame, which the dispatcher writes as the response.
                if let Ok(Some(v)) = forward.await {
                    for frame in v.closing() {
                        let _ = notifier_for_close.send(frame).await;
                    }
                }
                // Everything above reaches the wire before the response does.
                if let Some(s) = &v1_sink {
                    s.flush().await;
                }
                self.runner.unwatch_task_state(&turn_task_id);
                {
                    self.runner.unregister_client_notifier(&turn_task_id).await;
                    self.runner.unregister_steering(&turn_task_id).await;
                }
                outcome
            }
            None => self.runner.run_sync(spec).await,
        };
        self.emit_progress(&outcome.task().id, "synthesis", Some(100))
            .await;
        Ok(live.ended(outcome))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_runner::TaskRunner;

    fn user_params(task_id: Option<&str>) -> Value {
        let mut p = json!({
            "message": { "role": "user", "parts": [{ "kind": "text", "text": "hi" }] }
        });
        if let Some(id) = task_id {
            p["task_id"] = json!(id);
        }
        p
    }

    #[tokio::test]
    async fn supplied_task_id_flows_into_returned_task() {
        let handler = MessageSendHandler::new(Arc::new(TaskRunner::new_stub_echo()));
        let out = handler
            .handle(
                Some(user_params(Some("task-from-client"))),
                &RequestContext::none(),
            )
            .await
            .expect("handle ok");
        assert_eq!(
            out.get("id").and_then(Value::as_str),
            Some("task-from-client")
        );
    }

    /// PR #2795 review: a window whose choice the runtime no longer holds
    /// must not have its turn run on the agent's setting.
    #[tokio::test]
    async fn a_turn_whose_session_choice_is_not_held_is_refused_before_it_runs() {
        use crate::protocol::methods::session_overrides::SessionOverrides;
        use mur_common::session_choice::{EXPECT_EFFORT, EXPECT_PARAM, MISMATCH_MARKER};

        let sessions = SessionOverrides::new();
        let handler = MessageSendHandler::new(Arc::new(TaskRunner::new_stub_echo()))
            .with_sessions(sessions.clone());
        let mut p = user_params(Some("t1"));
        p["session_id"] = json!("win-a");
        p[EXPECT_PARAM] = json!({ EXPECT_EFFORT: "low" });

        let err = handler
            .handle(Some(p.clone()), &RequestContext::none())
            .await
            .expect_err("the runtime holds nothing for win-a");
        assert!(err.to_string().contains(MISMATCH_MARKER), "{err}");

        sessions.set_effort("win-a", Some(mur_common::llm::Effort::Low));
        let out = handler
            .handle(Some(p), &RequestContext::none())
            .await
            .expect("held: the turn runs");
        assert_eq!(out.get("id").and_then(Value::as_str), Some("t1"));
    }

    /// A client whose turn takes long enough for the beat loop to tick. The
    /// heartbeat guard is dropped when the handler returns, so beats can only
    /// be observed DURING a turn — which is also the only time they matter.
    struct SlowClient;
    #[async_trait::async_trait]
    impl crate::llm::LlmClient for SlowClient {
        async fn generate(
            &self,
            _req: crate::llm::LlmRequest,
        ) -> Result<crate::llm::LlmResponse, crate::llm::LlmError> {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            Ok(crate::llm::LlmResponse {
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                text: "slow reply".into(),
                input_tokens: 1,
                output_tokens: 1,
                model: "slow".into(),
                tool_calls: vec![],
                stop_reason: crate::llm::StopReason::EndTurn,
                registry_key: None,
            })
        }
        fn model_name(&self) -> &str {
            "slow"
        }
    }

    /// #1299's regression guard. A caller that sends no `task_id` — which is
    /// what `mur agent send` does — must still get `turn/heartbeat` frames.
    ///
    /// Before the fix the beat was `turn_task_id.as_ref().map(...)`, so a turn
    /// like this emitted no proof of life at all and the dial's 90 s liveness
    /// check fired while the agent was healthy and thinking. The dial resets
    /// that timer on ANY frame (`a2a_dial/stream.rs`), so what matters is that beats
    /// exist at all.
    #[tokio::test]
    async fn a_caller_with_no_task_id_still_gets_heartbeats() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Value>(64);
        let handler = MessageSendHandler::new(Arc::new(TaskRunner::with_llm(Arc::new(SlowClient))))
            .with_heartbeat_interval(std::time::Duration::from_millis(40));
        let out = handler
            .handle(
                Some(user_params(None)),
                &RequestContext::with_notifier(tx.clone()),
            )
            .await
            .expect("handle ok");
        let id = out.get("id").and_then(Value::as_str).unwrap_or_default();
        assert!(id.starts_with("task-"), "got {id:?}");

        drop(tx);
        let mut beat_ids = Vec::new();
        while let Ok(f) = rx.try_recv() {
            if f.get("method").and_then(Value::as_str) == Some("turn/heartbeat") {
                beat_ids.push(
                    f.get("params")
                        .and_then(|p| p.get("task_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("<missing>")
                        .to_string(),
                );
            }
        }
        assert!(
            !beat_ids.is_empty(),
            "a turn with no caller-supplied task_id must still beat"
        );
        // The beat carries the id the runtime minted, so a client can correlate
        // it with the task it is handed back.
        assert!(
            beat_ids.iter().all(|b| b == id),
            "beats must carry the turn's id {id:?}, got {beat_ids:?}"
        );
    }

    /// A caller that DOES send an id keeps beating too — the fix must not have
    /// traded one gate for another.
    #[tokio::test]
    async fn a_caller_with_a_task_id_also_gets_heartbeats() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Value>(64);
        let handler = MessageSendHandler::new(Arc::new(TaskRunner::with_llm(Arc::new(SlowClient))))
            .with_heartbeat_interval(std::time::Duration::from_millis(40));
        let _ = handler
            .handle(
                Some(user_params(Some("task-from-client"))),
                &RequestContext::with_notifier(tx.clone()),
            )
            .await
            .expect("handle ok");
        drop(tx);
        let mut beats = 0;
        while let Ok(f) = rx.try_recv() {
            if f.get("method").and_then(Value::as_str) == Some("turn/heartbeat") {
                assert_eq!(
                    f["params"]["task_id"].as_str(),
                    Some("task-from-client"),
                    "a supplied id must be honoured, not replaced"
                );
                beats += 1;
            }
        }
        assert!(beats > 0, "a supplied-id turn must beat as well");
    }

    /// The same turn also gets its HITL notifier and steering channel
    /// registered now, because all three were gated on the same optional id.
    /// Asserted through the id the caller gets back: the runtime minted it
    /// before the turn rather than a layer down, which is what un-gates them.
    #[tokio::test]
    async fn the_minted_id_is_the_one_the_caller_is_told_about() {
        let handler = MessageSendHandler::new(Arc::new(TaskRunner::new_stub_echo()));
        let out = handler
            .handle(Some(user_params(None)), &RequestContext::none())
            .await
            .expect("handle ok");
        let id = out.get("id").and_then(Value::as_str).unwrap_or_default();
        assert!(
            id.starts_with("task-") && id.len() > "task-".len(),
            "minted id must be a real id the caller can cancel by: {id:?}"
        );
    }

    #[tokio::test]
    async fn absent_task_id_is_back_compatible() {
        let handler = MessageSendHandler::new(Arc::new(TaskRunner::new_stub_echo()));
        let out = handler
            .handle(Some(user_params(None)), &RequestContext::none())
            .await
            .expect("handle ok");
        // Runner generated its own id (prefixed "task-"), not a client id.
        let id = out.get("id").and_then(Value::as_str).unwrap_or_default();
        assert!(id.starts_with("task-"), "generated id, got {id:?}");
        assert_ne!(id, "task-from-client");
    }
}

#[cfg(test)]
mod cwd_params {
    /// Both `message/send` and `channel/delegate` read the caller's directory
    /// from `context.cwd`; a delegate that dropped it opened no turn track.
    #[test]
    fn caller_cwd_is_read_from_context_and_absent_is_none() {
        let p = serde_json::json!({"context": {"cwd": "/repo", "task_id": "t"}});
        assert_eq!(
            super::caller_cwd(&p),
            Some(std::path::PathBuf::from("/repo"))
        );
        assert_eq!(super::caller_cwd(&serde_json::json!({})), None);
        assert_eq!(
            super::caller_cwd(&serde_json::json!({"context": {"cwd": 7}})),
            None
        );
    }
}

#[cfg(test)]
mod limits_params {
    /// The wire shape both handlers read: `limits.deadline_secs` is the
    /// caller's remaining clock; absent means "resolve from the scopes".
    #[test]
    fn deadline_secs_is_read_from_limits_and_absent_is_none() {
        let p = serde_json::json!({"limits": {"deadline_secs": 720}});
        assert_eq!(super::caller_deadline_secs(&p), Some(720));
        assert_eq!(super::caller_deadline_secs(&serde_json::json!({})), None);
        assert_eq!(
            super::caller_deadline_secs(&serde_json::json!({"limits": {"deadline_secs": -1}})),
            None
        );
    }
}
