//! JSON-RPC 2.0 dispatch + error code mapping (spec §8.8).

use crate::hitl::authority::AnswerProof;
use async_trait::async_trait;
use mur_common::{JsonRpcError, JsonRpcRequest, JsonRpcResponse, WireVersion};
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::sync::mpsc;

/// Per-request context handed to each handler. Carries the **issuing
/// connection's** notification sink so streaming handlers (`message/send`) emit
/// `message/delta` / `tool/approval_needed` to *that* connection only, instead
/// of a runtime-wide broadcast that would leak one client's tokens to another.
/// `notifier` is `None` for transports that don't stream per-connection (the
/// handler then falls back to any baked-in notifier).
#[derive(Clone, Default)]
pub struct RequestContext {
    pub notifier: Option<mpsc::Sender<Value>>,
    /// Who is on the other end of this connection, and whether it has
    /// redeemed a shim ticket. `None` for transports that cannot say.
    pub conn: Option<std::sync::Arc<crate::hitl::shim_ticket::Connection>>,
    /// Whether the peer may run this agent's tools (`tools/*`). Defaults to
    /// `false`, so a transport that cannot establish the peer is this agent
    /// (TCP, or a socket peer from another lineage) fails closed. Set only by
    /// [`RequestContext::owner`] and by the unix socket transport after its
    /// lineage walk names the peer [`Caller::SelfAgent`](crate::communication_policy::Caller).
    pub runs_tools: bool,
    /// Whether the peer is the agent's owner by construction: stdio, whose
    /// peer launched the runtime. Owner methods
    /// ([`mur_common::owner_call::OWNER_METHODS`]) are served to such a peer
    /// without proof; everyone else — the agent's own lineage included —
    /// must present one. Set only by [`RequestContext::owner`].
    pub owner: bool,
    /// The running peer agent this connection's lineage names, if any. It
    /// lets a task's submitter `tasks/get` / `tasks/cancel` that task without
    /// the owner's proof (#2488). Set only by the unix socket transport.
    pub peer_agent: Option<String>,
    /// The A2A wire version this request declared, read once by
    /// [`Dispatcher::dispatch`]. Handlers use it to pick the response shape;
    /// `Legacy` for anything built outside `dispatch`.
    pub wire: WireVersion,
    /// The JSON-RPC `id` of the request being handled, set by
    /// [`Dispatcher::dispatch`]. A streaming handler repeats it on every
    /// event it sends (A2A v1 spec 9.4.2).
    pub request_id: Option<Value>,
    /// Whether an approval answer carried the owner's proof. Set only by
    /// [`Dispatcher::dispatch`], which overwrites whatever a transport put
    /// here.
    pub answer_proof: AnswerProof,
}

impl RequestContext {
    /// A context with no per-connection notifier (single-client / non-streaming
    /// transports).
    pub fn none() -> Self {
        Self::default()
    }

    /// A context routing notifications to one connection's sink.
    pub fn with_notifier(notifier: mpsc::Sender<Value>) -> Self {
        Self {
            notifier: Some(notifier),
            conn: None,
            runs_tools: false,
            owner: false,
            peer_agent: None,
            wire: WireVersion::Legacy,
            request_id: None,
            answer_proof: AnswerProof::Missing,
        }
    }

    /// A context for the agent's owner: stdio, whose peer is the process
    /// that launched the runtime, and in-process callers.
    pub fn owner() -> Self {
        Self {
            runs_tools: true,
            owner: true,
            ..Self::default()
        }
    }

    /// A context whose answer proof the dispatcher accepted, for tests that
    /// call an answer handler directly.
    #[cfg(test)]
    pub fn proven() -> Self {
        Self {
            answer_proof: AnswerProof::Valid,
            ..Self::default()
        }
    }

    /// Mark whether this connection's peer may run the agent's tools.
    pub fn with_runs_tools(mut self, runs_tools: bool) -> Self {
        self.runs_tools = runs_tools;
        self
    }

    /// Refuse `method` unless the peer may run this agent's tools. A peer
    /// that passed `accepts_from` may talk to the agent; it may not borrow
    /// the agent's tools, vault and sandbox grants, or receive tool output
    /// that never taints the borrower's session (#2488).
    pub fn require_tool_access(&self, method: &str) -> Result<(), HandlerError> {
        if self.runs_tools {
            return Ok(());
        }
        Err(HandlerError::CommunicationDenied(format!(
            "{method} is served only to this agent's own processes"
        )))
    }

    /// Name the peer agent this connection's lineage resolved to.
    pub fn with_peer_agent(mut self, peer_agent: Option<String>) -> Self {
        self.peer_agent = peer_agent;
        self
    }

    /// Attach this connection's identity (unix socket transport).
    pub fn with_conn(mut self, conn: crate::hitl::shim_ticket::Connection) -> Self {
        self.conn = Some(std::sync::Arc::new(conn));
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HandlerError {
    #[error("parse error: {0}")]
    ParseError(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("invalid params: {0}")]
    InvalidParams(String),
    #[error("internal: {0}")]
    Internal(String),
    #[error("task not found: {0}")]
    TaskNotFound(String),
    #[error("task already completed: {0}")]
    TaskAlreadyCompleted(String),
    /// The caller named the task id of a turn that has not finished yet: it
    /// is running, or its last frames are still going out. Its own code so a
    /// caller that resent a request learns the first one was received, and
    /// can read it with `tasks/get`, instead of being handed a failed task.
    #[error("task id in use: {0}")]
    TaskIdInUse(String),
    /// A2A v1 `TaskNotCancelableError`: the task exists but cannot be
    /// cancelled (it has ended, or has no live generation to stop). Only
    /// produced for v1 callers; legacy `tasks/cancel` keeps `TaskNotFound`.
    #[error("task not cancelable: {0}")]
    TaskNotCancelable(String),
    #[error("capability not supported: {0}")]
    UnsupportedCapability(String),
    /// A2A v1 `UnsupportedOperationError`: the operation is not valid for
    /// the target as it stands (e.g. subscribing to a task that has ended).
    #[error("unsupported operation: {0}")]
    UnsupportedOperation(String),
    #[error("communication denied: {0}")]
    CommunicationDenied(String),
    #[error("approval expired: {0}")]
    ApprovalExpired(String),
    /// Someone else answered first; carries what they said
    /// ([`crate::hitl::verdict_word`]). Not `ApprovalExpired`: the call was
    /// decided, not dropped, so there is nothing to re-run.
    #[error("approval already answered: {0}")]
    ApprovalAnswered(&'static str),
    /// An `allow` that could not be shown to come from a human surface. Its
    /// own code so a sender can tell "you may not approve this" apart from
    /// "this approval window closed".
    #[error("approval refused: {0}")]
    ApprovalRefused(String),
    // ---- channel conversations (at-mention §7) ----
    /// `context.channel_id` names no channel directory on this host.
    #[error("unknown conversation: {0}")]
    UnknownConversation(String),
    /// The manifest was written by a newer build than this runtime.
    #[error("channel too new: {0}")]
    ChannelTooNew(String),
    /// The channel exists but is a fleet / workflow run or an agent's own
    /// log, not a conversation.
    #[error("channel is not a conversation: {0}")]
    ChannelNotConversation(String),
    /// This agent is not a participant of the channel.
    #[error("not a participant: {0}")]
    NotAParticipant(String),
    /// A `mur channel repair` is in progress on the channel.
    #[error("conversation repairing: {0}")]
    ConversationRepairing(String),
    /// The log cannot be trusted; [`HandlerError::data`] carries the
    /// serialized damage so a client can show its `reason` (and `lines`).
    #[error("conversation damaged: {0}")]
    ConversationDamaged(mur_channel::conversation::ConversationDamage),
    /// Too many turns already wait on this conversation.
    #[error("conversation busy: {0}")]
    ConversationBusy(String),
    /// The agent cannot admit another caller-named task right now: every
    /// slot in the submitter table belongs to a turn still running. Its own
    /// code so a caller retries later instead of reading it as a refusal.
    #[error("server busy: {0}")]
    ServerBusy(String),
}

/// `ErrorInfo.domain` for the errors A2A v1.0 itself defines.
const A2A_ERROR_DOMAIN: &str = "a2a-protocol.org";
/// `ErrorInfo.domain` for MUR's own extension errors.
const MUR_ERROR_DOMAIN: &str = "mur.run";
const ERROR_INFO_TYPE: &str = "type.googleapis.com/google.rpc.ErrorInfo";
/// VersionNotSupportedError (A2A v1.0.1 spec 5.4).
pub const VERSION_NOT_SUPPORTED_CODE: i32 = -32009;
/// UnsupportedOperationError (A2A v1.0.1 spec 5.4). Only v1 methods raise
/// it, so it has the same value on both wires.
pub const UNSUPPORTED_OPERATION_CODE: i32 = -32004;

/// A2A v1 `TaskNotCancelableError`. Only v1 `CancelTask` produces it; the
/// legacy -32002 "task cancelled" it collided with was never sent.
pub const TASK_NOT_CANCELABLE_CODE: i32 = -32002;

impl HandlerError {
    /// The JSON-RPC code. `Legacy` is every code MUR has always sent; `V1`
    /// moves only the two codes that collide with the A2A table
    /// (-32001/-32002), so a v1 caller never reads "already settled" as "not
    /// found". Every other extension code keeps its value in both modes.
    pub fn code(&self, wire: WireVersion) -> i32 {
        match (self, wire) {
            (Self::TaskNotFound(_), WireVersion::V1) => -32001,
            (Self::TaskAlreadyCompleted(_), WireVersion::V1) => -32040,
            (Self::TaskNotFound(_), _) => -32000,
            (Self::TaskAlreadyCompleted(_), _) => -32001,
            (Self::TaskNotCancelable(_), _) => TASK_NOT_CANCELABLE_CODE,
            (Self::ParseError(_), _) => -32700,
            (Self::InvalidRequest(_), _) => -32600,
            (Self::InvalidParams(_), _) => -32602,
            (Self::Internal(_), _) => -32603,
            (Self::UnsupportedCapability(_), _) => -32010,
            (Self::UnsupportedOperation(_), _) => UNSUPPORTED_OPERATION_CODE,
            (Self::CommunicationDenied(_), _) => -32011,
            (Self::ApprovalExpired(_), _) => -32012,
            (Self::ApprovalRefused(_), _) => -32013,
            (Self::ApprovalAnswered(_), _) => -32014,
            (Self::UnknownConversation(_), _) => -32020,
            (Self::ChannelTooNew(_), _) => -32021,
            (Self::ChannelNotConversation(_), _) => -32022,
            (Self::NotAParticipant(_), _) => -32023,
            (Self::ConversationRepairing(_), _) => -32024,
            (Self::ConversationDamaged(_), _) => -32025,
            (Self::ConversationBusy(_), _) => -32026,
            (Self::ServerBusy(_), _) => -32030,
            (Self::TaskIdInUse(_), _) => -32031,
        }
    }

    /// `ErrorInfo.reason` and domain, for v1 mode.
    fn reason(&self) -> (&'static str, &'static str) {
        match self {
            Self::TaskNotFound(_) => ("TASK_NOT_FOUND", A2A_ERROR_DOMAIN),
            Self::TaskAlreadyCompleted(_) => ("TASK_ALREADY_SETTLED", MUR_ERROR_DOMAIN),
            Self::TaskIdInUse(_) => ("TASK_ID_IN_USE", MUR_ERROR_DOMAIN),
            Self::TaskNotCancelable(_) => ("TASK_NOT_CANCELABLE", A2A_ERROR_DOMAIN),
            Self::ParseError(_) => ("PARSE_ERROR", MUR_ERROR_DOMAIN),
            Self::InvalidRequest(_) => ("INVALID_REQUEST", MUR_ERROR_DOMAIN),
            Self::InvalidParams(_) => ("INVALID_PARAMS", MUR_ERROR_DOMAIN),
            Self::Internal(_) => ("INTERNAL", MUR_ERROR_DOMAIN),
            Self::UnsupportedCapability(_) => ("UNSUPPORTED_CAPABILITY", MUR_ERROR_DOMAIN),
            Self::UnsupportedOperation(_) => ("UNSUPPORTED_OPERATION", A2A_ERROR_DOMAIN),
            Self::CommunicationDenied(_) => ("COMMUNICATION_DENIED", MUR_ERROR_DOMAIN),
            Self::ApprovalExpired(_) => ("APPROVAL_EXPIRED", MUR_ERROR_DOMAIN),
            Self::ApprovalRefused(_) => ("APPROVAL_REFUSED", MUR_ERROR_DOMAIN),
            Self::ApprovalAnswered(_) => ("APPROVAL_ANSWERED", MUR_ERROR_DOMAIN),
            Self::UnknownConversation(_) => ("UNKNOWN_CONVERSATION", MUR_ERROR_DOMAIN),
            Self::ChannelTooNew(_) => ("CHANNEL_TOO_NEW", MUR_ERROR_DOMAIN),
            Self::ChannelNotConversation(_) => ("CHANNEL_NOT_CONVERSATION", MUR_ERROR_DOMAIN),
            Self::NotAParticipant(_) => ("NOT_A_PARTICIPANT", MUR_ERROR_DOMAIN),
            Self::ConversationRepairing(_) => ("CONVERSATION_REPAIRING", MUR_ERROR_DOMAIN),
            Self::ConversationDamaged(_) => ("CONVERSATION_DAMAGED", MUR_ERROR_DOMAIN),
            Self::ConversationBusy(_) => ("CONVERSATION_BUSY", MUR_ERROR_DOMAIN),
            Self::ServerBusy(_) => ("SERVER_BUSY", MUR_ERROR_DOMAIN),
        }
    }

    /// Structured `JsonRpcError.data`. Legacy: the bare payload some errors
    /// carry, unchanged. V1: an array whose first element is a
    /// `google.rpc.ErrorInfo`, then any MUR payload as a further element.
    pub fn data(&self, wire: WireVersion) -> Option<Value> {
        let payload = match self {
            Self::ConversationDamaged(d) => serde_json::to_value(d).ok(),
            _ => None,
        };
        match wire {
            WireVersion::Legacy => payload,
            WireVersion::V1 => {
                let (reason, domain) = self.reason();
                let mut items = vec![error_info(reason, domain)];
                if let Some(mut p) = payload {
                    if let Some(o) = p.as_object_mut() {
                        o.insert("@type".into(), json!("type.mur.run/ConversationDamage"));
                    }
                    items.push(p);
                }
                Some(Value::Array(items))
            }
        }
    }
}

fn error_info(reason: &str, domain: &str) -> Value {
    json!({ "@type": ERROR_INFO_TYPE, "reason": reason, "domain": domain })
}

#[async_trait]
pub trait MethodHandler: Send + Sync {
    async fn handle(
        &self,
        params: Option<Value>,
        ctx: &RequestContext,
    ) -> Result<Value, HandlerError>;
}

pub struct Dispatcher {
    methods: HashMap<String, Box<dyn MethodHandler>>,
    owner_gate: Option<OwnerGate>,
    submitters: super::task_submitters::TaskSubmitters,
}

/// What the dispatcher needs to check an owner-method proof: the name the
/// proof is bound to, the home token it is keyed with, and the proofs already
/// spent, so each is good for one call (#2498).
struct OwnerGate {
    agent: String,
    authority: crate::hitl::authority::ApprovalAuthority,
    seen: mur_common::owner_call::SeenProofs,
}

impl OwnerGate {
    /// Check `proof` against this exact call and use it up. `params` are as
    /// the handler will get them: without the proof, `None` when none were
    /// sent.
    fn spend(
        &self,
        method: &str,
        params: Option<&Value>,
        proof: &str,
    ) -> Result<(), mur_common::owner_call::Refusal> {
        let now = mur_common::owner_call::now_secs();
        let signed = params.unwrap_or(&Value::Null);
        let stamp = self
            .authority
            .verify_owner(&self.agent, method, signed, proof, now)?;
        if self.seen.admit(&stamp, now) {
            Ok(())
        } else {
            Err(mur_common::owner_call::Refusal::Replayed)
        }
    }
}

impl Default for Dispatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl Dispatcher {
    pub fn new() -> Self {
        Self {
            methods: HashMap::new(),
            owner_gate: None,
            submitters: Default::default(),
        }
    }

    /// Check owner-method proofs as agent `agent`, keyed by `authority`'s
    /// token. Without this, an owner method is served to stdio only.
    pub fn with_owner_gate(
        mut self,
        agent: &str,
        authority: crate::hitl::authority::ApprovalAuthority,
    ) -> Self {
        self.owner_gate = Some(OwnerGate {
            agent: agent.to_string(),
            authority,
            seen: Default::default(),
        });
        self
    }

    /// Every registered method name, for coverage tests.
    pub fn method_names(&self) -> impl Iterator<Item = &str> {
        self.methods.keys().map(String::as_str)
    }

    /// Admit an owner method from stdio or with a valid proof; refuse it
    /// otherwise (#2488). The proof is removed from `params` either way, so
    /// no handler sees it and a non-owner method never carries one inward.
    ///
    /// An approval answer is never refused here, not even without a proof:
    /// anyone may deny. Its handler decides on what this returns. Stdio gets
    /// no exemption for those: nothing there shows a prompt to a person.
    fn gate_owner(
        &self,
        method: &str,
        params: &mut Option<Value>,
        ctx: &RequestContext,
    ) -> Result<AnswerProof, HandlerError> {
        let presented = params
            .as_mut()
            .and_then(Value::as_object_mut)
            .and_then(|o| o.remove(mur_common::owner_call::PARAM));
        let presented = presented.as_ref().and_then(Value::as_str);
        if mur_common::owner_call::is_answer_method(method) {
            return Ok(match (&self.owner_gate, presented) {
                (Some(gate), Some(p)) => match gate.spend(method, params.as_ref(), p) {
                    Ok(()) => AnswerProof::Valid,
                    Err(why) => AnswerProof::Refused(why),
                },
                _ => AnswerProof::Missing,
            });
        }
        if !mur_common::owner_call::is_owner_method(method) || ctx.owner {
            return Ok(AnswerProof::Missing);
        }
        if self.is_submitter_call(method, params.as_ref(), ctx) {
            return Ok(AnswerProof::Missing);
        }
        let deny = |why: &str| {
            Err(HandlerError::CommunicationDenied(format!(
                "{method} is served only to this agent's owner: {why}"
            )))
        };
        let Some(gate) = &self.owner_gate else {
            return deny("this transport cannot verify the owner");
        };
        if !gate.authority.has_token() {
            return deny(&mur_common::owner_call::Refusal::NoToken.to_string());
        }
        let Some(p) = presented else {
            return deny(
                "no owner proof; call it from the Hub or the `mur` CLI \
                 running as the same user and MUR_HOME",
            );
        };
        match gate.spend(method, params.as_ref(), p) {
            Ok(()) => Ok(AnswerProof::Missing),
            Err(why) => deny(&why.to_string()),
        }
    }

    /// Claim the caller-named `task_id` of a turn-starting call for the
    /// connection's peer agent (or for no agent), first claim wins. Returns
    /// the id when this call now holds the claim, to settle once it returns.
    fn claim_task(
        &self,
        method: &str,
        params: Option<&Value>,
        ctx: &RequestContext,
    ) -> Result<Option<String>, HandlerError> {
        use super::task_submitters::{Claim, SUBMIT_METHODS};
        if !SUBMIT_METHODS.contains(&method) {
            return Ok(None);
        }
        let Some(id) = params
            .and_then(|p| p.get("task_id"))
            .and_then(Value::as_str)
        else {
            return Ok(None);
        };
        match self.submitters.claim(id, ctx.peer_agent.as_deref()) {
            Claim::New => Ok(Some(id.to_string())),
            Claim::Taken => Ok(None),
            Claim::Full => Err(HandlerError::ServerBusy(format!(
                "{method}: too many running turns hold a caller-named task id; \
                 retry once one finishes"
            ))),
        }
    }

    /// True when a peer agent asks about, or stops, a task it submitted.
    fn is_submitter_call(
        &self,
        method: &str,
        params: Option<&Value>,
        ctx: &RequestContext,
    ) -> bool {
        use super::task_submitters::SUBMITTER_METHODS;
        let (Some(agent), true) = (
            ctx.peer_agent.as_deref(),
            SUBMITTER_METHODS.contains(&method),
        ) else {
            return false;
        };
        params
            .and_then(|p| p.get("id"))
            .and_then(Value::as_str)
            .is_some_and(|id| self.submitters.is_submitter(id, agent))
    }

    pub fn register(&mut self, name: &str, handler: Box<dyn MethodHandler>) {
        self.methods.insert(name.to_string(), handler);
    }

    pub async fn dispatch(
        &self,
        req: JsonRpcRequest,
        ctx: &RequestContext,
    ) -> Result<JsonRpcResponse, HandlerError> {
        let id = req.id.clone().unwrap_or(json!(null));
        if req.jsonrpc != "2.0" {
            return Ok(Self::err_response(
                id,
                -32600,
                "jsonrpc must be '2.0'",
                None,
            ));
        }
        // Read once. A caller that asked for a version we do not serve is told
        // so in the v1 shape, because it speaks v1.
        let wire = match WireVersion::parse(req.a2a_version.as_deref()) {
            Ok(w) => w,
            Err(declared) => {
                return Ok(Self::err_response(
                    id,
                    VERSION_NOT_SUPPORTED_CODE,
                    &format!("a2a_version {declared:?} is not supported (serves 0.3, 1.0)"),
                    Some(Value::Array(vec![error_info(
                        "VERSION_NOT_SUPPORTED",
                        A2A_ERROR_DOMAIN,
                    )])),
                ));
            }
        };
        // Handlers see the version the caller declared, so they can answer
        // in its shape.
        let mut ctx = RequestContext {
            wire,
            request_id: req.id.clone(),
            answer_proof: AnswerProof::Missing,
            ..ctx.clone()
        };
        let mut params = req.params;
        if self.methods.contains_key(&req.method) {
            match self.gate_owner(&req.method, &mut params, &ctx) {
                Ok(proof) => ctx.answer_proof = proof,
                Err(e) => {
                    tracing::warn!(method = %req.method, "refused an owner method from a non-owner peer");
                    return Ok(Self::err_response(
                        id,
                        e.code(wire),
                        &e.to_string(),
                        e.data(wire),
                    ));
                }
            }
        }
        let ctx = &ctx;
        let claimed = if self.methods.contains_key(&req.method) {
            match self.claim_task(&req.method, params.as_ref(), ctx) {
                Ok(c) => c,
                Err(e) => {
                    return Ok(Self::err_response(
                        id,
                        e.code(wire),
                        &e.to_string(),
                        e.data(wire),
                    ));
                }
            }
        } else {
            None
        };
        // Settles the claim however this call ends, including the future
        // being dropped mid-turn; a refusal releases the id (#2491 review).
        let mut settle = claimed.map(|task_id| SettleClaim {
            submitters: &self.submitters,
            task_id,
            accepted: true,
        });
        match self.methods.get(&req.method) {
            Some(handler) => match handler.handle(params, ctx).await.inspect_err(|_| {
                if let Some(s) = settle.as_mut() {
                    s.accepted = false;
                }
            }) {
                Ok(result) => Ok(JsonRpcResponse {
                    jsonrpc: "2.0".into(),
                    id,
                    result: Some(result),
                    error: None,
                }),
                Err(e) => Ok(Self::err_response(
                    id,
                    e.code(wire),
                    &e.to_string(),
                    e.data(wire),
                )),
            },
            None => Ok(Self::err_response(
                id,
                -32601,
                &format!("method not found: {}", req.method),
                None,
            )),
        }
    }

    fn err_response(id: Value, code: i32, message: &str, data: Option<Value>) -> JsonRpcResponse {
        JsonRpcResponse {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.to_string(),
                data,
            }),
        }
    }
}

/// Settles a submission's claim when its dispatch ends, however it ends.
struct SettleClaim<'a> {
    submitters: &'a super::task_submitters::TaskSubmitters,
    task_id: String,
    accepted: bool,
}

impl Drop for SettleClaim<'_> {
    fn drop(&mut self) {
        self.submitters.settle(&self.task_id, self.accepted);
    }
}

#[cfg(test)]
#[path = "a2a_server_owner_tests.rs"]
mod owner_tests;
