//! Gate B — the in-chat tool gate. `HitlDecision` / `HitlApprovals` are the
//! oneshot plumbing between the runner and `tool/hitl_respond`; `store` is the
//! memory of settled decisions; `batch` asks once per LLM response.

pub mod authority;
pub mod batch;
pub mod client_gone;
pub mod integrity;
pub mod intent;
pub mod park_alert;
pub mod parked;
pub mod release_map;
pub mod remembered;
pub mod reviewer_registry;
pub mod reviewer_respond;
pub mod shim_ticket;
pub mod ssh;
pub mod ssh_gate;
pub mod store;
pub mod undo_route;

pub use ssh::ssh_action_hash;

#[cfg(test)]
mod park_on_timeout_tests;
#[cfg(test)]
mod park_safety_tests;
#[cfg(test)]
mod store_integrity_tests;
#[cfg(test)]
mod surface_gate_tests;

/// Decision returned by the Hub (or any HITL responder) for a pending approval.
#[derive(Debug, Clone)]
pub struct HitlDecision {
    pub allow: bool,
    pub reason: Option<String>,
    /// Which surface answered (see [`mur_common::hitl::surface`]); `None` when
    /// the responder did not say, recorded as `UNKNOWN_SURFACE` — never guessed.
    pub surface: Option<String>,
    /// #2085: refused only because nobody who can answer is attached and
    /// nothing is remembered — "needs a human", not "a human said no". Always
    /// paired with `allow: false`; the call never runs.
    pub awaiting_human: bool,
    /// #2175: the `TaskError` code a refusal travels as. `None` =
    /// `hitl_denied`. A `pre_tool_use` hook's refusal sets its own
    /// (`hook_deny`, `hook_rewrite_unsupported`, `hook_error`) so a log reader
    /// can tell "a rule said no" from "a human said no" from "the rule broke".
    pub refusal_code: Option<&'static str>,
    /// Set only when the reviewer released the call (reviewer spec §4.3). It
    /// is a claim, not yet a release: the call runs only after the recheck and
    /// the checkpoint made right before execution.
    pub release: Option<Box<ReviewerRelease>>,
}

/// What a reviewer release carries from `tool/hitl_respond` to execution.
#[derive(Debug, Clone)]
pub struct ReviewerRelease {
    pub hitl_id: String,
    pub action_hash: String,
    pub call: batch::EligibleCall,
    pub verdict: mur_common::hitl::reviewer::ReviewerVerdict,
    pub cap_bytes: u64,
}

/// The word an `ApprovalAnswered` error carries for the earlier decision.
pub fn verdict_word(allow: bool) -> &'static str {
    if allow { "approved" } else { "denied" }
}

/// One approval waiting for an answer, and what its prompt said.
pub struct WaitingApproval {
    tx: tokio::sync::oneshot::Sender<HitlDecision>,
    /// What the prompt showed, unredacted. Kept in memory only.
    call: serde_json::Value,
}

/// Written by hand: the call may hold secrets, and must not reach a log.
impl std::fmt::Debug for WaitingApproval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaitingApproval")
            .field("call", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl WaitingApproval {
    /// `call` is the call exactly as `tool/approval_needed` sends it.
    pub fn new(tx: tokio::sync::oneshot::Sender<HitlDecision>, call: &serde_json::Value) -> Self {
        Self {
            tx,
            call: mur_common::hitl::shown::fields(call),
        }
    }

    /// The call, for `hitl/parked_call`.
    pub fn call(&self) -> &serde_json::Value {
        &self.call
    }

    /// Whether the answer was given for this call, as the surface received
    /// it. Showing all of it to the person is the surface's job. An agent
    /// that sits between a surface and its own runtime can show one call and
    /// pass the answer on under another call's id; the proof does not stop
    /// that, because the answer itself is genuine.
    pub fn was_shown(&self, presented: Option<&str>) -> bool {
        presented == Some(mur_common::hitl::shown::of_call(&self.call).as_str())
    }

    pub fn send(self, d: HitlDecision) -> Result<(), HitlDecision> {
        self.tx.send(d)
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// Shared map from hitl_id → the approval waiting under it.
pub type HitlApprovals =
    std::sync::Arc<tokio::sync::Mutex<std::collections::HashMap<String, WaitingApproval>>>;
