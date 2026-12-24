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
pub mod remembered;
pub mod reviewer_registry;
pub mod shim_ticket;
pub mod ssh;
pub mod ssh_gate;
pub mod store;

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
}

/// The word an `ApprovalAnswered` error carries for the earlier decision.
pub fn verdict_word(allow: bool) -> &'static str {
    if allow { "approved" } else { "denied" }
}

/// One approval waiting for an answer, and what its prompt said.
#[derive(Debug)]
pub struct WaitingApproval {
    tx: tokio::sync::oneshot::Sender<HitlDecision>,
    /// The hash of the prompt as sent, and of its `hitl/pending` entry. A
    /// surface saw one or the other.
    shown: [String; 2],
}

impl WaitingApproval {
    /// `call` is the call exactly as `tool/approval_needed` sends it, `label`
    /// the text `hitl/pending` lists it under.
    pub fn new(
        tx: tokio::sync::oneshot::Sender<HitlDecision>,
        call: &serde_json::Value,
        label: &str,
    ) -> Self {
        use mur_common::hitl::shown;
        let tool = call["tool_name"].as_str().unwrap_or_default();
        Self {
            tx,
            shown: [shown::of_call(call), shown::of_parked(tool, label)],
        }
    }

    /// Whether the person who answered was looking at this call. An agent
    /// that sits between a surface and its own runtime can show one call and
    /// pass the answer on under another call's id; the proof does not stop
    /// that, because the answer itself is genuine.
    pub fn was_shown(&self, presented: Option<&str>) -> bool {
        presented.is_some_and(|p| self.shown.iter().any(|s| s == p))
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
