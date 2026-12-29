//! The guarded tool-call sequence: the one place a MUR tool runs.
//!
//! Every obligation here fails silently when it is skipped — a missing mask
//! leaks instead of erroring, a missing task scope orphans a `bash` job
//! instead of erroring. `task_runner.rs` carried two comments warning that a
//! third execution site would break exactly those two things. This type is
//! the answer: one owner, so "is the rule kept?" is a question about one
//! place instead of a question about vigilance.
//!
//! It exists to have a second caller — the MCP server that serves MUR's
//! tools to a spawned CLI — without that caller becoming a second path.
//! See `docs/superpowers/specs/2026-09-16-mur-tool-mcp-server-design.md`.

mod bash_ceiling;
mod denial_escalation;
mod headless;
pub(crate) mod hook_gate;
mod intent_raise;
mod parked_state;
pub mod release;
pub(crate) use release::open_track;
mod reviewer_eligibility;
mod startup_waiver;
pub(crate) mod unfinished;

#[cfg(test)]
pub(crate) use bash_ceiling::COMMAND_PREVIEW_CHARS;

use std::collections::HashMap;
use std::sync::Arc;

use crate::hitl::HitlApprovals;
use crate::task_runner::{
    HITL_APPROVAL_REQUIRED, approval_required_message, approval_risk, call_floor, cap_step_output,
    deny_message, effective_call_policy, step_notification, task_error,
};
use mur_common::a2a::TaskError;
use mur_common::pty_session::terminals::Terminals;

pub(crate) type SharedTerminals = Arc<std::sync::Mutex<Terminals>>;

pub(crate) fn lock_terminals(t: &SharedTerminals) -> std::sync::MutexGuard<'_, Terminals> {
    t.lock().unwrap_or_else(|p| p.into_inner())
}

/// Everything the guarded sequence reads. Cloned from `TaskRunner` rather
/// than borrowed: the MCP server needs one that outlives any single turn's
/// borrow, and cloning `Arc`s and a small `Vec` per call is not a cost worth
/// a lifetime parameter here.
pub struct GuardedToolCall {
    pub(crate) tools: Vec<Arc<dyn crate::tools::ToolExecutor>>,
    pub(crate) tools_policy: Vec<mur_common::agent::ToolRule>,
    pub(crate) secrets: Option<Arc<crate::secrets::SecretVault>>,
    pub(crate) notifier: Option<tokio::sync::mpsc::Sender<serde_json::Value>>,
    pub(crate) client_notifiers:
        Arc<tokio::sync::Mutex<HashMap<String, crate::task_runner::ApprovalSink>>>,
    pub(crate) approval_sinks:
        Arc<tokio::sync::Mutex<HashMap<String, crate::task_runner::ApprovalSink>>>,
    pub(crate) one_shot_approvals: crate::task_runner::OneShotApprovals,
    /// #2150: see [`crate::task_runner::DelegatedTurns`].
    pub(crate) delegated_turns: crate::task_runner::DelegatedTurns,
    /// #2581: see [`crate::task_runner::denial_ledger::DenialLedger`].
    pub(crate) denial_ledger: crate::task_runner::denial_ledger::DenialLedger,
    /// The `mur pty` terminals this runtime saw being opened.
    pub(crate) terminals: SharedTerminals,
    pub(crate) agent_name: String,
    pub(crate) decision_store: Option<Arc<dyn crate::hitl::store::DecisionStore>>,
    pub(crate) hitl_timeout_secs: u32,
    /// #2085: headless turns allowed to wait for an approval.
    pub(crate) parking: crate::hitl::parked::Parking,
    pub(crate) pending_approvals: Option<HitlApprovals>,
    pub(crate) shim_trust: Option<crate::hitl::shim_ticket::ShimTrust>,
    /// B1 sandbox enforcing on this boot. `false` refuses every `Ask` tool
    /// before the gate asks — see `refuse_unsandboxed`.
    pub(crate) sandbox_enforcing: bool,
    /// #1814: where each call the bash tier ceiling stops is recorded
    /// (`telemetry/*.jsonl`). `None` on runners built without telemetry; the
    /// `info!` line in `record_bash_ceiling` is then the only trace.
    pub(crate) telemetry: Option<tokio::sync::mpsc::Sender<crate::telemetry_writer::Event>>,
    /// Layer 3 (`profile.yaml hitl.intent_check`): may RAISE a `bash` call's
    /// tier, never lower it. `None` = off.
    pub(crate) intent: Option<Arc<crate::hitl::intent::IntentChecker>>,
    /// #2175: the `pre_tool_use` gate hooks. `None` = no chain wired, so no
    /// hook rules apply — never "refuse everything".
    pub(crate) hooks: Option<hook_gate::HookGate>,
    /// This boot's `--no-hitl`, if an accepted startup override asked for it.
    /// Applied after the decision store — see `guarded/startup_waiver.rs`.
    pub(crate) startup_waiver: Option<mur_common::hitl::startup_waiver::StartupWaiver>,
    /// Open track roots by turn, for the reviewer's eligibility. Empty where
    /// no track exists (the MCP server), so nothing there is eligible.
    pub(crate) track_roots: crate::task_runner::TrackRoots,
    pub(crate) session_cwd: Option<crate::tools::fs_policy::SessionCwd>,
    /// Where eligible calls are remembered for the shadow reviewer.
    pub(crate) reviewer_registry: Option<Arc<crate::hitl::reviewer_registry::ReviewerRegistry>>,
    /// Reviewer releases of the open turns; undo and the track close read it.
    pub(crate) releases: Arc<crate::hitl::release_map::ReleaseMap>,
    /// Where a release is signed. `None` = nothing may be released.
    pub(crate) release_store: Option<Arc<crate::hitl::store::ChannelDecisionStore>>,
    /// Where the turn's task state lives, so a wait on a human shows as
    /// `InputRequired`. `None` = no registry (the MCP server).
    pub(crate) task_registry: Option<Arc<crate::task_runner::TaskRegistry>>,
}

/// D2 / D2b: with the B1 sandbox not enforcing, the agent can read its own
/// `identity.key` and sign an allow `verify_one` accepts — a fresh one or a
/// remembered one. No allow can be trusted, so asking could only end in a
/// refusal: after the human clicks allow, or at the HITL timeout. Refuse
/// before asking. Deliberately NOT recorded in the decision store: a
/// remembered deny would outlive this boot's sandbox state.
///
/// Points at `list-paths`, not "restart": its header names the mode the seal
/// ended in (`advisory-only`, `macos-sbpl-failed`, …), and a seal that failed
/// for a platform reason (no Landlock, `sandbox_init` refused) fails again on
/// every restart.
/// #2150: the tool result a `channel/delegate` turn's model reads when a call
/// needed an approval nobody attached can give. Says the call did not run and
/// the tool is gone for the turn; deliberately carries NO operator remedy
/// (`tool-allow`, `--ask`) — those go to the operator's log line, and a model
/// told how to widen its own permissions tends to ask for exactly that.
pub(crate) fn withheld_from_delegate(
    call_id: &str,
    tool_name: &str,
) -> crate::llm::ToolResultEntry {
    crate::llm::ToolResultEntry {
        call_id: call_id.to_string(),
        content: format!(
            "`{tool_name}` needs a human's approval and none can be given inside this delegated \
             turn — the call did not run and `{tool_name}` is unavailable for the rest of this \
             turn; do not call it again, and {NO_WORKAROUND}. Finish your reply with what you \
             have.",
            NO_WORKAROUND = crate::task_runner::NO_WORKAROUND
        ),
        is_error: true,
        status: crate::tools::ToolStatus::Denied {
            detail: format!("`{tool_name}` needs approval; withheld from a delegated turn"),
            scope: crate::tools::DenialScope::Tool,
        },
        images: Vec::new(),
    }
}

fn refuse_unsandboxed(agent_name: &str, tool_name: &str) -> crate::hitl::HitlDecision {
    let agent = if agent_name.is_empty() {
        "<agent>"
    } else {
        agent_name
    };
    crate::hitl::HitlDecision {
        release: None,
        allow: false,
        reason: Some(format!(
            "`{tool_name}` needs approval, and approvals are off because this agent's \
             sandbox is not enforcing — see `mur agent perm list-paths {agent}`"
        )),
        surface: None,
        awaiting_human: false,
        refusal_code: None,
    }
}

impl GuardedToolCall {
    /// D8: every tool executes inside the owner task's scope, from BOTH
    /// execute sites, so `bash` can stamp its job. One helper — a third site
    /// must call it too or its jobs belong to nobody.
    pub(crate) async fn execute_scoped(
        tool: &dyn crate::tools::ToolExecutor,
        task_id: &str,
        input: serde_json::Value,
    ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        crate::tools::bash_jobs::CURRENT_TASK_ID
            .scope(task_id.to_string(), tool.execute(input))
            .await
    }

    /// [`Self::execute_scoped`], and remember a terminal the call opened.
    async fn execute_call(
        &self,
        tool: &dyn crate::tools::ToolExecutor,
        task_id: &str,
        call: &crate::llm::ToolCallResult,
    ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        let out = Self::execute_scoped(tool, task_id, call.input.clone()).await;
        if let (Ok(out), Some(cmd)) = (
            &out,
            mur_common::hitl::intent::command(&call.tool_name, Some(&call.input)),
        ) {
            lock_terminals(&self.terminals).note(cmd, &out.text);
        }
        out
    }

    /// The `tool error:` text both execute sites persist with the turn,
    /// masked whole — one builder so the two sites cannot drift (#2917).
    fn masked_tool_error(&self, e: impl std::fmt::Display) -> String {
        self.masked(format!("tool error: {e}"))
    }

    /// The one place tool output is scrubbed before it can reach the model.
    /// BOTH tool-execution sites call this; a third site must too, or that
    /// tool's output reaches the model unmasked.
    pub(crate) fn masked(&self, output: String) -> String {
        match &self.secrets {
            Some(v) => v.mask(&output).into_owned(),
            None => output,
        }
    }

    /// Gate B for one response. #2581: every exit of the decision below
    /// passes through here, so a refused `Destructive` call is always
    /// recorded for the conversation — one call site, no return path that
    /// forgets.
    pub(crate) async fn gate_response(
        &self,
        task_id: &str,
        calls: &[crate::llm::ToolCallResult],
    ) -> (
        HashMap<String, crate::hitl::HitlDecision>,
        HashMap<String, String>,
    ) {
        let intent = self.intent_raises(task_id, calls).await;
        let raised = self.lift_after_denial(task_id, calls, intent.clone()).await;
        let gate = self.gate_response_inner(task_id, calls, &raised);
        let (mut out, step_ids) = self.or_record(task_id, calls, &intent, &raised, gate).await;
        self.arm_denial_escalation(task_id, calls, &intent, &raised, &out);
        self.arm_reviewer_hold(task_id, &out);
        self.withhold_lifted(task_id, calls, &mut out);
        (out, step_ids)
    }

    async fn gate_response_inner(
        &self,
        task_id: &str,
        calls: &[crate::llm::ToolCallResult],
        raised: &HashMap<String, mur_common::hitl::RiskTier>,
    ) -> (
        HashMap<String, crate::hitl::HitlDecision>,
        HashMap<String, String>,
    ) {
        use mur_common::agent::ToolPolicy;
        let known: std::collections::HashSet<String> =
            self.tools.iter().map(|t| t.name().to_string()).collect();
        let mut pending = Vec::new();
        let mut out = HashMap::new();
        let mut step_ids = HashMap::new();
        let entry = self.approval_sinks.lock().await.get(task_id).cloned();
        let mut hooked = self.pre_tool_use(task_id, calls).await;
        for call in calls {
            let lift = raised.get(&call.call_id).copied();
            let policy =
                effective_call_policy(&self.tools_policy, &call.tool_name, Some(&call.input));
            if !known.contains(&call.tool_name) || policy == ToolPolicy::Deny {
                continue;
            }
            // #2175: a gate hook's refusal stands whatever the policy says;
            // its ask lifts an `Allow` exactly as an intent raise does.
            let (hook_asks, one_shot) = match hooked.remove(&call.call_id) {
                Some(hook_gate::HookVerdict::Refuse(d)) => {
                    out.insert(call.call_id.clone(), d);
                    continue;
                }
                Some(hook_gate::HookVerdict::Ask { one_shot }) => (true, one_shot),
                None => (false, false),
            };
            // An intent raise turns an `Allow` into an ask: the model saw
            // something the static floor could not. It never turns an ask
            // into an allow — there is no path here that skips one.
            let asks = policy == ToolPolicy::Ask || lift.is_some() || hook_asks;
            if !asks {
                continue;
            }
            // #1814: a refusal is a stop too — doctor's job is "how often
            // does the ceiling stop this agent". A call the decision store
            // answers is recorded below only if it still reaches a human.
            if !self.sandbox_enforcing {
                self.record_bash_ceiling(task_id, call).await;
                out.insert(
                    call.call_id.clone(),
                    refuse_unsandboxed(&self.agent_name, &call.tool_name),
                );
                continue;
            }
            let step_id = uuid::Uuid::now_v7().to_string();
            step_ids.insert(call.call_id.clone(), step_id.clone());
            let mut p = crate::hitl::batch::pending(
                &self.agent_name,
                step_id,
                call,
                approval_risk(&self.tools_policy, &call.tool_name, Some(&call.input)).max(lift),
                crate::task_runner::ask_origin::ask_origin(
                    &self.tools_policy,
                    &call.tool_name,
                    Some(&call.input),
                    lift,
                    hook_asks,
                ),
            );
            // Either can say so; neither may take it back.
            p.one_shot |= one_shot;
            p.static_risk =
                mur_common::hitl::tool_tier::classify(&call.tool_name, Some(&call.input));
            p.detail = mur_common::pty_session::card::detail(
                &call.tool_name,
                &call.input,
                &lock_terminals(&self.terminals),
                p.risk.max(Some(p.static_risk)),
                |s| self.masked(s.to_owned()),
            );
            p.prompt = self.refusal_note(task_id, call).await;
            let final_risk = p.risk.map_or(p.static_risk, |r| r.max(p.static_risk));
            let facts = reviewer_eligibility::ConversationFacts {
                hook_asked: hook_asks,
                intent_raised: lift.is_some(),
                explicit_ask_rule: p.origin.explicit,
                denial_held: self.denial_ledger.reviewer_held(task_id),
            };
            p.reviewer = self.reviewer_call(task_id, call, p.static_risk, final_risk, &facts);
            pending.push(p);
        }
        // #2085: a caller that cannot approve is refused only AFTER the
        // decision store had its say, so an answer the human already gave
        // (e.g. from `mur agent cli --ask`) serves a headless `mur agent
        // send` too. Before the sink check: this caller never needs one.
        if let Some((sink, false)) = &entry {
            self.settle_headless(task_id, calls, pending, sink, &mut out)
                .await;
            return (out, step_ids);
        }
        if pending.is_empty() {
            return (out, step_ids);
        }
        let routed = entry.map(|(tx, _)| tx);
        let notifier = routed.as_ref().or(self.notifier.as_ref());
        let (Some(pa), Some(notifier)) = (&self.pending_approvals, notifier) else {
            // fail-closed: no approval sink => deny.
            for c in pending {
                self.record_pending_ceiling(task_id, calls, &c).await;
                out.insert(
                    c.call_id,
                    crate::hitl::HitlDecision {
                        release: None,
                        allow: false,
                        reason: Some("no approval channel available".into()),
                        surface: None,
                        awaiting_human: false,
                        refusal_code: None,
                    },
                );
            }
            return (out, step_ids);
        };
        let remember = !self.one_shot_approvals.lock().await.contains(task_id);
        // #2712: a turn the user moved to the background has no one watching
        // it, so a call nobody has answered parks (listed by `hitl/pending`)
        // instead of being denied when the ordinary timeout runs out.
        let background = self.parking.is_background(task_id);
        let timeout = if background {
            // A turn whose client disconnected waits only what is left of
            // its cap; one the user moved keeps the full background wait.
            match self.parking.disconnect_cap(task_id) {
                Some(until) => until.saturating_duration_since(std::time::Instant::now()),
                None => crate::hitl::parked::BACKGROUND_PARK_MAX,
            }
        } else {
            std::time::Duration::from_secs(self.hitl_timeout_secs as u64)
        };
        let gate = crate::hitl::batch::BatchGate {
            task_id,
            timeout,
            approvals: pa,
            notifier,
            store: self.decision_store.as_ref(),
            shim_trust: self.shim_trust.as_ref(),
            remember,
            parking: background.then_some(&self.parking),
            background_watch: (!background).then_some(&self.parking),
            reviewer_registry: self.reviewer_registry.as_deref(),
        };
        let (settled, ask) = gate.recall(pending).await;
        out.extend(settled);
        let ask = self.apply_waiver(task_id, ask, remember, &mut out).await;
        let held = self.held_by_tier(&ask);
        for c in &ask {
            self.record_pending_ceiling(task_id, calls, c).await;
        }
        unfinished::note_settled(&out);
        out.extend(self.ask_parked(task_id, &gate, ask).await);
        startup_waiver::explain_held(&mut out, &held);
        (out, step_ids)
    }

    pub(crate) async fn handle_tool_call(
        &self,
        task_id: &str,
        call: &crate::llm::ToolCallResult,
        decision: Option<crate::hitl::HitlDecision>,
        step_id: Option<String>,
    ) -> Result<crate::llm::ToolResultEntry, TaskError> {
        use crate::llm::ToolResultEntry;

        // 1. Find tool — if no matching tool, return unknown-tool result immediately (skip HITL)
        let tool = self
            .tools
            .iter()
            .find(|t| t.name() == call.tool_name)
            .cloned();

        if tool.is_none() {
            let msg = unknown_tool_message(&call.tool_name, self.tools.iter().map(|t| t.name()));
            return Ok(ToolResultEntry {
                call_id: call.call_id.clone(),
                content: msg.clone(),
                is_error: true,
                status: crate::tools::ToolStatus::Denied {
                    detail: msg,
                    // Not `Tool`: an unknown name was never in the request
                    // list, so there is nothing to withdraw. This used to be
                    // special-cased by sniffing the content string for
                    // "unknown tool" — the exact anti-pattern `ToolStatus`
                    // exists to end.
                    scope: crate::tools::DenialScope::Action,
                },
                images: Vec::new(),
            });
        }

        // Resolve step notifier once (route by task id, fall back to baked notifier).
        // Used for step/started + step/completed in both Allow and Ask arms.
        let step_notifier: Option<tokio::sync::mpsc::Sender<serde_json::Value>> = {
            let routed = self
                .client_notifiers
                .lock()
                .await
                .get(task_id)
                .map(|(tx, _)| tx.clone());
            routed.or_else(|| self.notifier.clone())
        };
        let step_id = step_id.unwrap_or_else(|| uuid::Uuid::now_v7().to_string());

        // 1b. Policy gate: check before executing.
        {
            use mur_common::agent::ToolPolicy;
            let policy =
                effective_call_policy(&self.tools_policy, &call.tool_name, Some(&call.input));
            // `gate_response` decides nothing for an `Allow` call unless the
            // intent check raised it; a decision present means it asked, and
            // the answer — allow or deny — must be honoured, not skipped.
            let policy = if policy == ToolPolicy::Allow && decision.is_some() {
                ToolPolicy::Ask
            } else {
                policy
            };
            if policy == ToolPolicy::Allow
                && let Some(floor) =
                    call_floor(&self.tools_policy, &call.tool_name, Some(&call.input))
                && floor.waived
            {
                // #1786: the opt-out must leave a trail every time it acts.
                tracing::warn!(
                    tool = %call.tool_name,
                    builtin_tier = ?floor.tier,
                    rule = floor.rule.as_deref().unwrap_or(""),
                    "builtin tier floor waived by bypass_builtin_tier_floor; running without approval"
                );
            }
            match policy {
                ToolPolicy::Deny => {
                    return Ok(ToolResultEntry {
                        call_id: call.call_id.clone(),
                        content: format!(
                            "Tool `{}` is denied by policy — it is unavailable for the rest of this turn; do not call it again; {}",
                            call.tool_name,
                            crate::task_runner::NO_WORKAROUND
                        ),
                        is_error: true,
                        status: crate::tools::ToolStatus::Denied {
                            detail: format!("Tool `{}` is denied by policy.", call.tool_name),
                            scope: crate::tools::DenialScope::Tool,
                        },
                        images: Vec::new(),
                    });
                }
                ToolPolicy::Allow => {
                    // Execute without HITL gate below.
                    let tool = tool.unwrap();
                    if let Some(ref n) = step_notifier {
                        let _ = n
                            .send(step_notification(
                                "step/started",
                                serde_json::json!({
                                    "step_id": step_id,
                                    "task_id": task_id,
                                    "kind": "tool",
                                    "name": call.tool_name,
                                    "args": call.input,
                                }),
                            ))
                            .await;
                    }
                    let t0 = std::time::Instant::now();
                    let (output, status, is_error, images) = match self
                        .execute_call(tool.as_ref(), task_id, call)
                        .await
                    {
                        Ok(out) => (self.masked(out.text), out.status, false, out.images),
                        // Same refusal handling as the Ask path below —
                        // there are two execute sites, and a fix that
                        // lands on one of them is not a fix.
                        Err(crate::tools::ToolError::NotAuthorized(msg)) => (
                            format!(
                                "{msg} — `{}` is unavailable for the rest of this turn; do not call it again; {}",
                                call.tool_name,
                                crate::task_runner::NO_WORKAROUND
                            ),
                            crate::tools::ToolStatus::Denied {
                                detail: msg,
                                scope: crate::tools::DenialScope::Tool,
                            },
                            true,
                            Vec::new(),
                        ),
                        // Masked like the `Ok` arm: the error is saved with
                        // the turn and can quote the command (#2917).
                        Err(e) => (
                            self.masked_tool_error(e),
                            crate::tools::ToolStatus::Failed { exit_code: -1 },
                            true,
                            Vec::new(),
                        ),
                    };
                    if let Some(ref n) = step_notifier {
                        let (out, truncated, full_len) = cap_step_output(&output);
                        let _ = n
                            .send(step_notification(
                                "step/completed",
                                serde_json::json!({
                                    "step_id": step_id,
                                    "task_id": task_id,
                                    "ok": !is_error,
                                    "output": out,
                                    "truncated": truncated,
                                    "full_len": full_len,
                                    "error": if is_error {
                                        serde_json::Value::String(output.clone())
                                    } else {
                                        serde_json::Value::Null
                                    },
                                    "denied": matches!(status, crate::tools::ToolStatus::Denied { .. }),
                                    "running": matches!(status, crate::tools::ToolStatus::Running { .. }),
                                    "duration_ms": t0.elapsed().as_millis() as u64,
                                }),
                            ))
                            .await;
                    }
                    return Ok(ToolResultEntry {
                        call_id: call.call_id.clone(),
                        content: output,
                        is_error,
                        status,
                        images,
                    });
                }
                ToolPolicy::Ask => {
                    // P3: the decision was made in `gate_response`, before any
                    // call of this response ran. Absent = the gate never saw
                    // this call; deny, never execute.
                    let decision = decision.unwrap_or(crate::hitl::HitlDecision {
                        release: None,
                        allow: false,
                        reason: Some("no approval decision for this call".into()),
                        surface: None,
                        awaiting_human: false,
                        refusal_code: None,
                    });
                    let decision = self.settle_release(task_id, call, decision).await;
                    if let Some(entry) = denial_escalation::withheld_result(call, &decision) {
                        return Ok(entry);
                    }
                    if decision.awaiting_human {
                        // #2150: inside a fleet step nobody can answer, and
                        // ending the turn here discards the deliverable the
                        // model had already finished and skips every step
                        // downstream. Refuse the call to the model instead:
                        // nothing runs, the tool is withdrawn for the rest of
                        // the turn (spec §3.8), and the model finishes with
                        // what it has. Not a bypass: the operator's remedy is
                        // unchanged, only who is told. A one-shot `mur agent
                        // send` still fails the turn so its caller can approve
                        // and resend.
                        if self.delegated_turns.lock().await.contains(task_id) {
                            tracing::warn!(
                                task_id,
                                tool = %call.tool_name,
                                reason = decision.reason.as_deref().unwrap_or(""),
                                "delegated turn: approval-needing call withheld from the model; turn continues"
                            );
                            let entry = withheld_from_delegate(&call.call_id, &call.tool_name);
                            if let Some(ref n) = step_notifier {
                                let _ = n
                                    .send(step_notification(
                                        "step/completed",
                                        serde_json::json!({
                                            "step_id": step_id,
                                            "task_id": task_id,
                                            "ok": false,
                                            "output": entry.content,
                                            "truncated": false,
                                            "full_len": entry.content.len(),
                                            "error": decision.reason,
                                            "denied": true,
                                            "running": false,
                                            "duration_ms": 0,
                                        }),
                                    ))
                                    .await;
                            }
                            return Ok(entry);
                        }
                        return Err(task_error(
                            HITL_APPROVAL_REQUIRED,
                            approval_required_message(
                                decision.reason.as_deref(),
                                mur_common::hitl::tool_tier::pty::asks_every_time(
                                    &call.tool_name,
                                    Some(&call.input),
                                ),
                            ),
                            true,
                        ));
                    }
                    if !decision.allow {
                        return Err(task_error(
                            decision
                                .refusal_code
                                .unwrap_or(crate::task_runner::HITL_DENIED),
                            deny_message(decision.reason.as_deref()),
                            false,
                        ));
                    }
                    // Approved: fall through to execute below.
                }
            }
        }

        // 2. Execute the tool
        let tool = tool.unwrap();
        if let Some(ref n) = step_notifier {
            let _ = n
                .send(step_notification(
                    "step/started",
                    serde_json::json!({
                        "step_id": step_id,
                        "task_id": task_id,
                        "kind": "tool",
                        "name": call.tool_name,
                        "args": call.input,
                    }),
                ))
                .await;
        }
        let t0_ask = std::time::Instant::now();
        let (output, status, is_error, images) = match self
            .execute_call(tool.as_ref(), task_id, call)
            .await
        {
            Ok(out) => (self.masked(out.text), out.status, false, out.images),
            // A refusal is terminal for the tool this turn (spec §3.8): say
            // so once; the loop withdraws it from the next request.
            Err(crate::tools::ToolError::NotAuthorized(msg)) => (
                format!(
                    "{msg} — `{}` is unavailable for the rest of this turn; do not call it again; {}",
                    call.tool_name,
                    crate::task_runner::NO_WORKAROUND
                ),
                crate::tools::ToolStatus::Denied {
                    detail: msg,
                    scope: crate::tools::DenialScope::Tool,
                },
                true,
                Vec::new(),
            ),
            Err(e) => (
                self.masked_tool_error(e),
                crate::tools::ToolStatus::Failed { exit_code: -1 },
                true,
                Vec::new(),
            ),
        };
        if let Some(ref n) = step_notifier {
            let (out, truncated, full_len) = cap_step_output(&output);
            let _ = n
                .send(step_notification(
                    "step/completed",
                    serde_json::json!({
                        "step_id": step_id,
                        "task_id": task_id,
                        "ok": !is_error,
                        "output": out,
                        "truncated": truncated,
                        "full_len": full_len,
                        "error": if is_error {
                            serde_json::Value::String(output.clone())
                        } else {
                            serde_json::Value::Null
                        },
                        "denied": matches!(status, crate::tools::ToolStatus::Denied { .. }),
                        "running": matches!(status, crate::tools::ToolStatus::Running { .. }),
                        "duration_ms": t0_ask.elapsed().as_millis() as u64,
                    }),
                ))
                .await;
        }

        // The HITL approval gate now runs PRE-execution in the `Ask` policy
        // arm above (issue #3), so by the time we reach here the tool has been
        // approved and executed. Return its output.
        Ok(ToolResultEntry {
            call_id: call.call_id.clone(),
            content: output,
            is_error,
            status,
            images,
        })
    }
}

/// The error for a call naming no registered tool (#2464).
///
/// A bare MCP name (`mur_job_status`) is the common miss: runtime-authored
/// descriptions teach it ("Poll mur_job_status <run_id>"), while the sandbox
/// registers `mcp__<server>__mur_job_status`. A plain "unknown tool" made a 4B
/// scheduled turn give up. The hint only NAMES the candidates — it never runs
/// one, so a policy rule written against the full name cannot be sidestepped
/// by calling the bare one.
pub(crate) fn unknown_tool_message<'a>(
    called: &str,
    registered: impl Iterator<Item = &'a str>,
) -> String {
    let suffix = format!("__{called}");
    let matches: Vec<&str> = registered
        .filter(|n| n.starts_with("mcp__") && n.ends_with(&suffix))
        .collect();
    if matches.is_empty() {
        return format!("unknown tool: {called}");
    }
    format!(
        "unknown tool: {called} — call it by its full name: {}",
        matches.join(" or ")
    )
}

#[cfg(test)]
mod tests {
    /// `ToolExecutor::execute` may be called from exactly one file.
    ///
    /// Not style. Each call site has to carry the policy gate, the HITL
    /// decision, the task scope and the secret mask, and every one of those
    /// fails silently when it is missed — the output is simply unmasked, the
    /// job simply has no owner. This is the check that was missing when
    /// `task_runner.rs` resorted to asking in comments.
    ///
    /// `tools/` is exempt because a tool's own unit tests call it directly:
    /// 76 of the crate's 77 call sites are exactly that.
    ///
    /// If this fails, the fix is to route the new caller through
    /// `GuardedToolCall`, not to widen the test.
    #[test]
    fn execute_is_called_from_guarded_only() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let tools = src.join("tools");
        let mut offenders = Vec::new();
        let mut stack = vec![src];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("read_dir") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().is_none_or(|e| e != "rs") || path.starts_with(&tools) {
                    continue;
                }
                let text = std::fs::read_to_string(&path).expect("read");
                for (i, line) in text.lines().enumerate() {
                    if line.contains(".execute(") {
                        offenders.push(format!("{}:{}", path.display(), i + 1));
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "ToolExecutor::execute called outside tools/guarded.rs — route it \
             through GuardedToolCall instead:\n{}",
            offenders.join("\n")
        );
    }
}
