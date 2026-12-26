//! A2A method dispatcher wiring and the HITL response handlers.

use super::*;

/// `tool/hitl_respond`: deliver a decision to a pending in-chat tool gate.
///
/// Trust boundary: `surface` is asserted by the caller and is NOT verified
/// here. What authenticates an allow is the owner proof the dispatcher
/// checked, judged by `authority.check_from`, and that the prompt the person
/// saw is the one this call sent (`WaitingApproval::was_shown`). A trusted
/// shim connection is NOT enough: it may deny its own turn's approvals, never
/// allow them (#2747). Anything that holds the home's token can therefore
/// claim a human surface (`cli`, `hub`, ...) and have its decision replayed
/// (spec §7). The shadow path must never dial this method; it records its
/// verdicts through its own. In mode `on` the reviewer's allow does arrive
/// here, under its own surface, and `ReviewerResponder` decides whether it
/// releases anything.
pub(super) struct HitlRespondHandler {
    pub(super) pending_approvals: crate::hitl::HitlApprovals,
    pub(super) authority: crate::hitl::authority::ApprovalAuthority,
    pub(super) shim_trust: crate::hitl::shim_ticket::ShimTrust,
    /// Where a delivered answer is noted, and a late one looked up.
    pub(super) parking: crate::hitl::parked::Parking,
    /// Turns a reviewer verdict into a release. `None` = none is accepted.
    pub(super) reviewer: Option<crate::hitl::reviewer_respond::ReviewerResponder>,
}

#[async_trait::async_trait]
impl crate::protocol::a2a_server::MethodHandler for HitlRespondHandler {
    async fn handle(
        &self,
        params: Option<serde_json::Value>,
        ctx: &crate::protocol::a2a_server::RequestContext,
    ) -> Result<serde_json::Value, crate::protocol::a2a_server::HandlerError> {
        let p = params.ok_or_else(|| {
            crate::protocol::a2a_server::HandlerError::InvalidParams("missing params".into())
        })?;
        let hitl_id = p["hitl_id"]
            .as_str()
            .ok_or_else(|| {
                crate::protocol::a2a_server::HandlerError::InvalidParams("missing hitl_id".into())
            })?
            .to_string();
        let allow = p["allow"].as_bool().ok_or_else(|| {
            crate::protocol::a2a_server::HandlerError::InvalidParams("missing allow".into())
        })?;
        let reason = p["reason"].as_str().map(str::to_string);
        let mut surface = p["surface"].as_str().map(str::to_string);
        // Checked BEFORE the pending entry is taken: a refused allow must not
        // consume the gate, or a spawned tool could burn the human's answer.
        let trusted_shim = self.shim_trust.authorizes(ctx.conn.as_deref(), &hitl_id);
        let refuse = |r: crate::hitl::authority::Refusal| {
            tracing::warn!(hitl_id = %hitl_id, refusal = ?r, "refused a HITL allow");
            crate::protocol::a2a_server::HandlerError::ApprovalRefused(r.message())
        };
        self.authority
            .check_from(allow, ctx.answer_proof, trusted_shim)
            .map_err(refuse)?;
        let mut approvals = self.pending_approvals.lock().await;
        let was_shown = approvals
            .get(&hitl_id)
            .map(|w| w.was_shown(p[mur_common::hitl::shown::PARAM].as_str()));
        if allow && was_shown == Some(false) {
            return Err(refuse(crate::hitl::authority::Refusal::WrongPrompt));
        }
        // A deny passes the checks above unauthenticated, but its surface is
        // only a claim. Remembered under a human surface it would replay for
        // the full TTL as the owner's decision, so anyone who can reach the
        // socket could plant one (#2637). It still blocks this request; it
        // is just recorded as a non-human answer. So is an owner's deny of
        // another prompt: nobody said no to this call.
        // A trusted shim's deny is an MCP client's answer: pinned to `mcp`
        // whatever it claims, so it is never mistaken for the owner's.
        let owner_answered =
            self.authority.authenticates(ctx.answer_proof) && was_shown == Some(true);
        if !allow && !owner_answered {
            surface = Some(
                if trusted_shim {
                    mur_common::hitl::surface::MCP_SURFACE
                } else {
                    mur_common::hitl::surface::UNKNOWN_SURFACE
                }
                .to_string(),
            );
        }
        // A reviewer allow is decided here, never as an ordinary answer. A
        // refusal leaves the call pending for the human.
        let mut release = None;
        if allow && surface.as_deref() == Some(mur_common::hitl::surface::REVIEWER_SURFACE) {
            let refused = crate::protocol::a2a_server::HandlerError::ApprovalRefused;
            if !approvals.contains_key(&hitl_id) {
                return Err(refused("the call is no longer waiting".into()));
            }
            let r = self
                .reviewer
                .as_ref()
                .ok_or_else(|| "this runtime accepts no reviewer release".to_string())
                .and_then(|r| r.release(&hitl_id, &p))
                .map_err(refused)?;
            release = Some(Box::new(r));
        }
        let Some(waiting) = approvals.remove(&hitl_id) else {
            // Another surface showing the same prompt answered it first.
            if let Some(allowed) = self.parking.answer_of(&hitl_id) {
                return Err(crate::protocol::a2a_server::HandlerError::ApprovalAnswered(
                    crate::hitl::verdict_word(allowed),
                ));
            }
            // Otherwise the approval window already closed: the gate timed out
            // (and auto-denied) before the decision arrived. A generic
            // TaskNotFound read as a cryptic JSON-RPC blob in murmur; say what
            // actually happened and what to do about it.
            return Err(crate::protocol::a2a_server::HandlerError::ApprovalExpired(
                "this approval window already closed — the tool call was auto-denied \
                 at timeout (or the decision was already delivered); re-run the request"
                    .to_string(),
            ));
        };
        // Noted before it is sent: the gate stops listing the call as soon as
        // it is woken, and a client must then find the answer. Under the lock,
        // so a second answer sees either the entry or this note. A gate that
        // stopped waiting was not answered.
        if !waiting.is_closed() {
            self.parking.note_answer(&hitl_id, allow);
        }
        let _ = waiting.send(crate::hitl::HitlDecision {
            release,
            allow,
            reason,
            surface,
            awaiting_human: false,
            refusal_code: None,
        });
        drop(approvals);
        Ok(serde_json::json!({}))
    }
}

pub(super) struct HitlTestRequestHandler {
    pub(super) pending_approvals: crate::hitl::HitlApprovals,
    pub(super) notifier: tokio::sync::mpsc::Sender<serde_json::Value>,
}

#[async_trait::async_trait]
impl crate::protocol::a2a_server::MethodHandler for HitlTestRequestHandler {
    async fn handle(
        &self,
        params: Option<serde_json::Value>,
        ctx: &crate::protocol::a2a_server::RequestContext,
    ) -> Result<serde_json::Value, crate::protocol::a2a_server::HandlerError> {
        let p = params.unwrap_or(serde_json::json!({}));
        let tool_name = p["tool_name"].as_str().unwrap_or("bash").to_string();
        let tool_input = p["tool_input"].clone();
        let timeout_secs = p["timeout_secs"].as_u64().unwrap_or(300);
        let hitl_id = uuid::Uuid::now_v7().to_string();
        let (tx, _rx) = oneshot::channel::<crate::hitl::HitlDecision>();
        let notification = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "tool/approval_needed",
            "params": {
                "hitl_id": hitl_id,
                "tool_name": tool_name,
                "tool_input": tool_input,
                "prompt": format!("Run `{tool_name}`?"),
                "timeout_ms": timeout_secs * 1000,
            }
        });
        self.pending_approvals.lock().await.insert(
            hitl_id.clone(),
            crate::hitl::WaitingApproval::new(tx, &notification["params"]),
        );
        // Route to the issuing connection when present (diagnostic method, but
        // it must not broadcast to other clients either); fall back otherwise.
        let _ = ctx
            .notifier
            .as_ref()
            .unwrap_or(&self.notifier)
            .send(notification)
            .await;
        Ok(serde_json::json!({"hitl_id": hitl_id}))
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_dispatcher(
    profile: &Arc<Profile>,
    runner: &Arc<TaskRunner>,
    mur_home: &Path,
    notifier: tokio::sync::mpsc::Sender<serde_json::Value>,
    pending_approvals: crate::hitl::HitlApprovals,
    identity: &Arc<AgentIdentity>,
    agent_name: &str,
    key_version: u32,
    model_switch: Option<Arc<crate::llm::switchable::ModelSwitchHandle>>,
    runtime_skills: Arc<crate::skills::RuntimeSkills>,
    secrets: Arc<crate::secrets::SecretVault>,
    approval_authority: crate::hitl::authority::ApprovalAuthority,
    egress_proxy: Option<crate::sandbox::egress_proxy::EgressProxyHandle>,
) -> Dispatcher {
    // Owner methods need a proof keyed by the home token and bound to this
    // agent's name (#2488); see `mur_common::owner_call`.
    let mut d = Dispatcher::new().with_owner_gate(agent_name, approval_authority.clone());
    let approvals_for_reading = pending_approvals.clone();
    d.register("agent/card", Box::new(CardHandler::new(profile.clone())));
    // One table for the life of the runtime: `/model` and `/effort` from a
    // murmur window land here keyed by its session id, and that window's
    // `message/send` turns read them back — no other window sees them.
    let sessions = crate::protocol::methods::session_overrides::SessionOverrides::new();
    d.register(
        "message/send",
        Box::new(
            MessageSendHandler::new(runner.clone())
                .with_streaming(notifier.clone())
                .with_sessions(sessions.clone()),
        ),
    );
    // A2A v1 streaming (decision A1): the same turn as `message/send`, framed
    // as `StreamResponse` events, for callers that declare `1.0` only.
    d.register(
        crate::protocol::methods::stream_v1::SEND_STREAMING_MESSAGE,
        Box::new(
            crate::protocol::methods::stream_v1::SendStreamingMessageHandler::new(
                MessageSendHandler::new(runner.clone()).with_sessions(sessions.clone()),
            ),
        ),
    );
    // A2A v1 `SubscribeToTask`: a second connection follows a live task.
    d.register(
        crate::protocol::methods::subscribe_v1::SUBSCRIBE_TO_TASK,
        Box::new(
            crate::protocol::methods::subscribe_v1::SubscribeToTaskHandler::new(runner.clone()),
        ),
    );
    d.register(
        "channel/delegate",
        Box::new(
            crate::protocol::methods::channel_delegate::ChannelDelegateHandler::new(
                runner.clone(),
                identity.clone(),
                agent_name.to_string(),
                key_version,
                mur_home.to_path_buf(),
            ),
        ),
    );
    // Channel consult, answerer side (§D3). Registered on every runtime: the
    // handler itself refuses on a backend or platform that cannot confine
    // the turn, naming why, so a dialer never mistakes it for a missing
    // method.
    d.register(
        crate::protocol::methods::channel_consult::CHANNEL_CONSULT_METHOD,
        Box::new(
            crate::protocol::methods::channel_consult::ChannelConsultHandler::new(
                runner.clone(),
                identity.clone(),
                agent_name.to_string(),
                key_version,
                mur_home.to_path_buf(),
                &profile.agent_home,
            ),
        ),
    );
    d.register("tasks/get", Box::new(TasksGetHandler::new(runner.clone())));
    d.register(
        "tasks/cancel",
        Box::new(TasksCancelHandler::new(runner.clone())),
    );
    d.register(
        "tasks/list",
        Box::new(TasksListHandler::new(runner.clone())),
    );
    d.register(
        "tools/list",
        Box::new(crate::protocol::methods::tools::ToolsListHandler::new(
            runner.clone(),
        )),
    );
    d.register(
        "tools/call",
        Box::new(crate::protocol::methods::tools::ToolsCallHandler::new(
            runner.clone(),
        )),
    );
    d.register(
        "turn/steer",
        Box::new(crate::protocol::methods::turn::TurnSteerHandler {
            runner: runner.clone(),
        }),
    );
    d.register(
        "turn/background",
        Box::new(crate::protocol::methods::turn::TurnBackgroundHandler {
            runner: runner.clone(),
        }),
    );
    d.register(
        "skills/get",
        Box::new(crate::protocol::methods::skills::SkillsGetHandler::new(
            mur_home.to_path_buf(),
        )),
    );
    d.register(
        mur_common::hitl::TOOL_HITL_RESPOND_METHOD,
        Box::new(HitlRespondHandler {
            pending_approvals: pending_approvals.clone(),
            authority: approval_authority.clone(),
            shim_trust: runner.shim_trust(),
            parking: runner.parking(),
            reviewer: Some(crate::hitl::reviewer_respond::ReviewerResponder {
                mur_home: mur_home.to_path_buf(),
                agent: agent_name.to_string(),
                registry: runner.reviewer_registry(),
            }),
        }),
    );
    d.register(
        "shim/hello",
        Box::new(crate::protocol::methods::shim::ShimHelloHandler {
            trust: runner.shim_trust(),
        }),
    );
    d.register(
        "tool/test_hitl_request",
        Box::new(HitlTestRequestHandler {
            pending_approvals,
            notifier,
        }),
    );
    // murmur /model hot-switch. Single-model agents swap the client; chain
    // and routing agents swap the primary and keep the chain
    // (`chain_switch_handle`). Only echo/misconfigured agents get no handle —
    // they surface method-not-found and the TUI degrades to a profile write +
    // restart hint.
    if let Some(switch) = model_switch {
        d.register(
            "model/set",
            Box::new(crate::protocol::methods::model_set::ModelSetHandler::new(
                switch,
                sessions.clone(),
            )),
        );
    }
    // murmur /effort. Unlike model/set this is registered unconditionally:
    // effort is a per-call parameter, so there is no client to rebuild and no
    // agent shape that cannot accept one.
    d.register(
        "effort/set",
        Box::new(crate::protocol::methods::effort_set::EffortSetHandler::new(
            runner.clone(),
            sessions,
        )),
    );
    // murmur `/remember` and `/forget` run in the CLI process; this is how they
    // tell the running agent its memory set changed.
    d.register(
        "memory/reload",
        Box::new(crate::protocol::methods::memory_reload::MemoryReloadHandler::new(runtime_skills)),
    );
    // murmur `/secret`. The CLI has already written the keychain and
    // `profile.secrets`; this is how the sealed runtime learns without a
    // restart. Registered unconditionally: every agent shape can carry an
    // environment variable.
    d.register(
        "secret/set",
        Box::new(crate::protocol::methods::secret_set::SecretSetHandler::new(
            secrets.clone(),
        )),
    );
    // #1907: just-in-time egress grants. Only when a proxy exists; without
    // one there is no scoped server to grant for, and method-not-found says so.
    if let Some(proxy) = egress_proxy {
        d.register(
            mur_common::egress_event::GRANT_METHOD,
            Box::new(
                crate::protocol::methods::egress_grant::EgressGrantHandler::new(
                    proxy,
                    approval_authority.clone(),
                ),
            ),
        );
    }
    d.register(
        "secret/delete",
        Box::new(crate::protocol::methods::secret_set::SecretDeleteHandler::new(secrets)),
    );
    // `mur agent hitl list|forget` (#1806). Same channel, key and key version
    // as the gate's own store in `supervisor_runner::provider`, so a
    // revocation written here is one the gate verifies.
    let decisions = Arc::new(crate::hitl::store::ChannelDecisionStore::new(
        mur_home.to_path_buf(),
        agent_name.to_string(),
        identity.clone(),
        key_version,
    ));
    runner.set_release_store(decisions.clone());
    d.register(
        mur_common::hitl::HITL_LIST_METHOD,
        Box::new(crate::protocol::methods::hitl_memory::HitlListHandler::new(
            decisions.clone(),
        )),
    );
    d.register(
        mur_common::hitl::HITL_FORGET_METHOD,
        Box::new(crate::protocol::methods::hitl_memory::HitlForgetHandler::new(decisions.clone())),
    );
    d.register(
        mur_common::hitl::HITL_PENDING_METHOD,
        Box::new(crate::protocol::methods::hitl_pending::HitlPendingHandler::new(runner.parking())),
    );
    d.register(
        mur_common::hitl::HITL_PARKED_CALL_METHOD,
        Box::new(crate::protocol::methods::hitl_pending::ParkedCallHandler {
            approvals: approvals_for_reading,
            authority: approval_authority.clone(),
        }),
    );
    // Reviewer spec §9: audit-only shadow verdicts. Same store (channel, key,
    // key version) as the gate, so the note verifies; same registry the gate
    // fills, so a verdict can only describe a call the runtime marked.
    d.register(
        mur_common::hitl::HITL_SHADOW_VERDICT_METHOD,
        Box::new(
            crate::protocol::methods::hitl_shadow::HitlShadowHandler::new(
                decisions.clone(),
                runner.reviewer_registry(),
                approval_authority.clone(),
            ),
        ),
    );
    d.register(
        mur_common::hitl::HITL_UNDO_METHOD,
        Box::new(crate::protocol::methods::hitl_undo::HitlUndoHandler {
            store: decisions.clone(),
            releases: runner.releases(),
            authority: approval_authority.clone(),
        }),
    );
    d.register(
        mur_common::hitl::HITL_REVIEWER_TRIP_METHOD,
        Box::new(
            crate::protocol::methods::hitl_undo::HitlReviewerTripHandler {
                store: decisions.clone(),
                authority: approval_authority.clone(),
            },
        ),
    );
    // Shadow-skip spec §6.3: the in-scope gates that got no verdict, under
    // the verdict's own key, so each gate has one record.
    d.register(
        mur_common::hitl::HITL_SHADOW_SKIP_METHOD,
        Box::new(
            crate::protocol::methods::hitl_shadow_skip::HitlShadowSkipHandler::new(
                decisions,
                runner.reviewer_registry(),
                approval_authority.clone(),
            ),
        ),
    );
    d
}
