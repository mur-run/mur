//! What a turn that ended while its question was open leaves behind.
//!
//! `tasks/cancel` drops the gate at its `await`, before anything is recorded.
//! Pressing stop instead of answering is a no, so each call still waiting
//! counts as refused, and one that was answered counts as answered.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};

use mur_common::hitl::RiskTier;
use tokio::sync::oneshot::Receiver;

use super::GuardedToolCall;
use crate::hitl::HitlDecision;
use crate::llm::ToolCallResult;

/// Marks a call nobody had answered when the turn ended.
const STOPPED: &str = "turn_stopped";

type Tiers = HashMap<String, RiskTier>;
/// call id → what the person said so far.
type Asked = Arc<Mutex<HashMap<String, HitlDecision>>>;

tokio::task_local! {
    /// The calls this gate has asked about. Each holds a no until answered.
    static ASKED: Asked;
}

/// The answers a batch waits for, in the order of its calls. The gate reads
/// them one at a time, so a later call can be answered while an earlier one
/// still waits. Dropping this notes each answer nobody read.
pub(crate) struct Answers {
    asked: Option<Asked>,
    waiting: Vec<(String, Receiver<HitlDecision>)>,
}

impl Answers {
    pub(crate) fn new(waiting: Vec<(String, Receiver<HitlDecision>)>) -> Self {
        // Unset where a caller asks outside a gated response.
        let asked = ASKED.try_with(Arc::clone).ok();
        if let Some(asked) = &asked {
            let unanswered = waiting.iter().map(|(id, _)| (id.clone(), stopped()));
            lock(asked).extend(unanswered);
        }
        Self { asked, waiting }
    }

    pub(crate) fn receiver(&mut self, index: usize) -> &mut Receiver<HitlDecision> {
        &mut self.waiting[index].1
    }

    pub(crate) fn note(&self, call_id: &str, decision: &HitlDecision) {
        if let Some(asked) = &self.asked {
            lock(asked).insert(call_id.to_owned(), decision.clone());
        }
    }
}

impl Drop for Answers {
    fn drop(&mut self) {
        for (call_id, mut rx) in std::mem::take(&mut self.waiting) {
            if let Ok(decision) = rx.try_recv() {
                self.note(&call_id, &decision);
            }
        }
    }
}

/// Note what is settled already when the gate asks about the rest, so a refusal
/// among it is recorded even if the turn ends during the question.
pub(super) fn note_settled(settled: &HashMap<String, HitlDecision>) {
    let _ = ASKED.try_with(|asked| {
        let settled = settled.iter().map(|(id, d)| (id.clone(), d.clone()));
        lock(asked).extend(settled);
    });
}

impl GuardedToolCall {
    /// Await `gate`. If the turn ends first, record what it was asking.
    pub(super) async fn or_record<T>(
        &self,
        task_id: &str,
        calls: &[ToolCallResult],
        intent: &Tiers,
        raised: &Tiers,
        gate: impl Future<Output = T>,
    ) -> T {
        let unfinished = Unfinished {
            gate: self,
            task_id,
            calls,
            intent,
            raised,
            asked: Asked::default(),
        };
        let out = ASKED.scope(unfinished.asked.clone(), gate).await;
        // It ended by itself: the caller records it.
        lock(&unfinished.asked).clear();
        out
    }
}

struct Unfinished<'a> {
    gate: &'a GuardedToolCall,
    task_id: &'a str,
    calls: &'a [ToolCallResult],
    intent: &'a Tiers,
    raised: &'a Tiers,
    asked: Asked,
}

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        let out = std::mem::take(&mut *lock(&self.asked));
        if out.is_empty() {
            return;
        }
        // The stop is a person's no to what was left, so a yes given just
        // before it does not end the reviewer's hold.
        if out.values().any(|d| d.refusal_code == Some(STOPPED)) {
            self.gate.denial_ledger.hold_reviewer(self.task_id);
        } else {
            self.gate.arm_reviewer_hold(self.task_id, &out);
        }
        self.gate
            .arm_denial_escalation(self.task_id, self.calls, self.intent, self.raised, &out);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn stopped() -> HitlDecision {
    HitlDecision {
        release: None,
        allow: false,
        reason: Some("the turn was stopped before this was answered".into()),
        surface: None,
        awaiting_human: false,
        refusal_code: Some(STOPPED),
    }
}
