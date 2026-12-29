//! Gate B, batched: every `Ask` call of one LLM response is resolved before
//! any of them runs â a settled decision from the store, or ONE
//! `tool/approval_needed` carrying all of them. Each call keeps its own
//! `hitl_id` and its own oneshot, so `tool/hitl_respond` is unchanged and no
//! single answer can release more than one call.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use super::store::{DecisionStore, Settled, chat_action_hash};
use super::{HitlApprovals, HitlDecision};

/// One `Ask` call awaiting a decision.
#[derive(Clone)]
pub struct PendingCall {
    pub call_id: String,
    pub step_id: String,
    pub tool_name: String,
    pub tool_input: serde_json::Value,
    pub action_hash: String,
    /// #1600: the tier the CLI's session lanes gate on. Gate B fills it with
    /// `approval_risk(..)` (the profile's strictest declared `risk:`) maxed
    /// with any layer-3 intent raise, so it is the FINAL tier, not the
    /// profile-declared one. `None` = undeclared and not raised.
    pub risk: Option<mur_common::hitl::RiskTier>,
    /// #2175: this call alone neither reads nor writes `store`, whatever the
    /// gate's `remember` says — a `pre_tool_use` hook asked a question about
    /// this turn (B0 rule 4), not about the tool.
    pub one_shot: bool,
    /// Where the ask came from, for the `--no-hitl` waiver. Carried on the
    /// call because the headless path receives only `Vec<PendingCall>`.
    /// `AskOrigin::default()` (no flag) is never waived, so a site that never
    /// computed it fails closed.
    pub origin: mur_common::hitl::startup_waiver::AskOrigin,
    /// The tier the static classifier gives this call alone, before any
    /// profile `risk:` or intent raise. The reviewer's eligibility compares it
    /// with the final tier (spec §4 rule 1).
    pub static_risk: mur_common::hitl::RiskTier,
    /// What a person answering elsewhere is shown; see `ParkedCall::detail`.
    pub detail: Option<String>,
    /// Why it asks, when the call does not show it. Covered by `hitl::shown`.
    pub prompt: Option<&'static str>,
    /// Where the gate put this call for the reviewer (spec §4, shadow-skip
    /// §6.1). Shadow mode reports it on the wire; nothing here acts on it.
    pub reviewer: ReviewerTriage,
}

/// The gate's reviewer triage of one call (shadow-skip spec §6.1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ReviewerTriage {
    Eligible(EligibleCall),
    /// In scope (static-`Destructive` `bash`), excluded by the named rule,
    /// with the audit-only detail the shadow-skip note carries (`None` for
    /// most reasons; see `mur_common::hitl::reviewer::unparsed_detail`).
    NotEligible(mur_common::hitl::reviewer::IneligibleReason, Option<String>),
    /// Outside the reviewer's population: no wire field, no record.
    #[default]
    OutOfScope,
}

/// A call the gate found eligible for the reviewer, with what it resolved:
/// the canonical paths the operands name and their size for the §6 cap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EligibleCall {
    pub paths: Vec<std::path::PathBuf>,
    /// Total bytes under `paths`; `None` = past the sizing ceiling.
    pub bytes: Option<u64>,
    /// The turn track's canonical root the paths were checked against
    /// (`TrackRoots`). Sent on the wire so the reviewer's prompt states the
    /// real root, not the CLI's cwd.
    pub track_root: std::path::PathBuf,
    /// The directory relative operands were resolved in: the call's own `cwd`,
    /// else the turn's. Sent for the same reason as `track_root`; the CLI only
    /// knows the project directory, which is not where the turn runs.
    pub cwd: std::path::PathBuf,
}

pub struct BatchGate<'a> {
    pub task_id: &'a str,
    pub timeout: Duration,
    pub approvals: &'a HitlApprovals,
    pub notifier: &'a tokio::sync::mpsc::Sender<serde_json::Value>,
    pub store: Option<&'a Arc<dyn DecisionStore>>,
    /// Records which task raised each approval, so a trusted shim can answer
    /// only its own turn's. `None` = no CLI-spawn track wired.
    pub shim_trust: Option<&'a crate::hitl::shim_ticket::ShimTrust>,
    /// `false` = one-shot approvals for this turn: `store` is neither read nor
    /// written (#1783). A review session's answer must not become the agent's
    /// standing policy, and a standing policy must not answer for the review.
    pub remember: bool,
    /// #2085: list each asked call in `hitl/pending` while it waits, for a
    /// headless turn whose answer comes from another terminal. `None` = an
    /// attached client is the audience; nothing to list.
    pub parking: Option<&'a super::parked::Parking>,
    /// #2712: a foreground ask whose turn may be moved to the background
    /// while it waits. When it is, the wait stops counting down and the
    /// unanswered calls park, exactly as if they had been asked in the
    /// background. `None` = nothing to watch (already parking, or headless).
    pub background_watch: Option<&'a super::parked::Parking>,
    /// Where eligible calls are remembered by `hitl_id` for the shadow
    /// reviewer. `None` = nobody is listening; the wire field is still sent.
    pub reviewer_registry: Option<&'a super::reviewer_registry::ReviewerRegistry>,
}

/// The wire key a call carries when it is reviewer-eligible. Absent otherwise:
/// a client that has never heard of it reads `false` (spec §4.3).
pub const REVIEWER_ELIGIBLE_FIELD: &str = "reviewer_eligible";

/// The wire key an in-scope, excluded call carries: the reason code.
/// Informational for the CLI; the runtime never reads it back.
pub const REVIEWER_INELIGIBLE_FIELD: &str = "reviewer_ineligible";

/// The wire key an eligible call carries next to [`REVIEWER_ELIGIBLE_FIELD`]:
/// the canonical turn-track root. Never sent on any other call.
pub const TRACK_ROOT_FIELD: &str = "track_root";
/// The wire key for [`EligibleCall::cwd`], next to [`TRACK_ROOT_FIELD`].
pub const TURN_CWD_FIELD: &str = "turn_cwd";

pub(crate) const TIMED_OUT: &str = "timed out";

/// True for the decision [`BatchGate::ask`] gives a call nobody answered in
/// time â no human said anything, so a headless caller reports it as still
/// needing approval rather than as a denial (#2085). Also true once
/// `explain_held` has rewritten the reason to name the tier (#2313): it is
/// still the same unanswered ask.
pub fn is_timeout(d: &HitlDecision) -> bool {
    !d.allow
        && (d.reason.as_deref() == Some(TIMED_OUT)
            || d.refusal_code == Some(mur_common::hitl::startup_waiver::TIER_NOT_WAIVED))
}

impl BatchGate<'_> {
    /// Resolve every pending call. Returns `call_id â decision`; every input
    /// call has an entry (timeout and store-denials included).
    pub async fn resolve(&self, calls: Vec<PendingCall>) -> HashMap<String, HitlDecision> {
        let (mut out, ask) = self.recall(calls).await;
        out.extend(self.ask(ask).await);
        out
    }

    /// Split `calls` into those a remembered decision settles (answered here)
    /// and those only a human can answer (returned for [`Self::ask`]). Two
    /// steps so a caller can tell a call that stopped for a human from one
    /// the store answered â #1814 counts only the first.
    pub async fn recall(
        &self,
        calls: Vec<PendingCall>,
    ) -> (HashMap<String, HitlDecision>, Vec<PendingCall>) {
        let mut out = HashMap::with_capacity(calls.len());
        let mut ask = Vec::new();
        for c in calls {
            let settled = match self.store {
                Some(s) if self.remember && !c.one_shot => s.lookup(&c.action_hash).await,
                _ => None,
            };
            match settled {
                Some(Settled::Allow) => {
                    out.insert(c.call_id, remembered(true));
                }
                Some(Settled::Deny) => {
                    out.insert(c.call_id, remembered(false));
                }
                None => ask.push(c),
            }
        }
        (out, ask)
    }

    /// List one asked call in `hitl/pending` for up to `wait`.
    fn park_call(
        &self,
        parking: &super::parked::Parking,
        hitl_id: &str,
        c: &PendingCall,
        wait: Duration,
    ) {
        let now = chrono::Utc::now();
        parking.park(super::parked::ParkedCall {
            hitl_id: hitl_id.to_string(),
            task_id: self.task_id.to_string(),
            tool_name: c.tool_name.clone(),
            label: mur_common::hitl::label::decision_label(&c.tool_name, &c.tool_input),
            detail: c.detail.clone(),
            parked_at: now,
            expires_at: now + chrono::Duration::from_std(wait).unwrap_or(chrono::Duration::MAX),
            // Asked from inside the turn's generation, where the channel
            // scope is bound.
            channel_id: crate::task_runner::origin_channel::current(),
        });
    }

    /// Ask a human about every call in `ask`, as ONE batch. Every call gets
    /// an entry (timeouts included). Call [`Self::recall`] first: this never
    /// consults the store.
    pub async fn ask(&self, ask: Vec<PendingCall>) -> HashMap<String, HitlDecision> {
        let mut out = HashMap::with_capacity(ask.len());
        if ask.is_empty() {
            return out;
        }
        let batch_id = uuid::Uuid::now_v7().to_string();
        let mut all: Vec<(String, PendingCall)> = Vec::with_capacity(ask.len());
        let mut rxs = Vec::with_capacity(ask.len());
        let mut wire = Vec::with_capacity(ask.len());
        {
            let mut pa = self.approvals.lock().await;
            for c in ask {
                let hitl_id = uuid::Uuid::now_v7().to_string();
                let (tx, rx) = tokio::sync::oneshot::channel::<HitlDecision>();
                if let Some(t) = self.shim_trust {
                    t.record_owner(&hitl_id, self.task_id);
                }
                if let Some(p) = self.parking {
                    self.park_call(p, &hitl_id, &c, self.timeout);
                }
                wire.push(serde_json::json!({
                    "hitl_id": hitl_id,
                    "step_id": c.step_id,
                    "tool_name": c.tool_name,
                    "tool_input": c.tool_input,
                    "action_hash": c.action_hash,
                }));
                if let Some(obj) = wire.last_mut().and_then(|w| w.as_object_mut()) {
                    if let Some(risk) = c.risk {
                        obj.insert("risk".into(), serde_json::json!(risk));
                    }
                    if let Some(why) = c.prompt {
                        obj.insert("prompt".into(), serde_json::json!(why));
                    }
                    match &c.reviewer {
                        ReviewerTriage::Eligible(e) => {
                            obj.insert(REVIEWER_ELIGIBLE_FIELD.into(), serde_json::json!(true));
                            obj.insert(TRACK_ROOT_FIELD.into(), serde_json::json!(e.track_root));
                            obj.insert(TURN_CWD_FIELD.into(), serde_json::json!(e.cwd));
                        }
                        ReviewerTriage::NotEligible(r, _) => {
                            obj.insert(REVIEWER_INELIGIBLE_FIELD.into(), serde_json::json!(r));
                        }
                        ReviewerTriage::OutOfScope => {}
                    }
                    if let Some(reg) = self.reviewer_registry {
                        reg.insert(&hitl_id, &c.action_hash, &c.reviewer);
                    }
                }
                let sent = wire.last().expect("pushed above");
                pa.insert(hitl_id.clone(), super::WaitingApproval::new(tx, sent));
                rxs.push((c.call_id.clone(), rx));
                all.push((hitl_id, c));
            }
        }
        let mut answers = crate::tools::guarded::unfinished::Answers::new(rxs);
        // #2839: whatever ends this ask (every call settled, the parked wait
        // expiring, or the future being dropped) retracts the batch's inbox
        // notice, if one was written. Held until the end of the function, so a
        // partly answered batch keeps it.
        let _retract = self
            .background_watch
            .map(|parking| super::park_alert::RetractOnDrop {
                parking,
                batch_id: batch_id.clone(),
            });
        let first = &wire[0];
        let mut notification = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "tool/approval_needed",
            "params": {
                "batch_id": batch_id,
                "task_id": self.task_id,
                "timeout_ms": self.timeout.as_millis() as u64,
                // Legacy single-call fields = the first call, for clients that
                // predate `calls`. Their answer lands on calls[0]; the rest
                // time out and deny, which is the fail-closed direction.
                "step_id": first["step_id"],
                "hitl_id": first["hitl_id"],
                "tool_name": first["tool_name"],
                "tool_input": first["tool_input"],
                "calls": wire,
            }
        });
        for k in ["risk", "prompt"] {
            if let Some(v) = first.get(k) {
                notification["params"][k] = v.clone();
            }
        }
        let _ = self.notifier.send(notification).await;

        // One deadline for the whole batch; each oneshot is awaited in turn
        // against what is left of it.
        let mut wait = Wait {
            batch_id: &batch_id,
            deadline: tokio::time::Instant::now() + self.timeout,
            escalated: self.parking.is_some(),
        };
        for (index, (hitl_id, c)) in all.iter().enumerate() {
            let rx = answers.receiver(index);
            let waited = self.wait_one(rx, &mut wait, &all[index..]).await;
            if let Some(t) = self.shim_trust {
                t.forget_owner(hitl_id);
            }
            // A call upgraded mid-wait was parked through `background_watch`,
            // not `parking`: unlist it too once it is settled. Unparking an id
            // that was never listed is a no-op.
            if let Some(p) = self.parking.or(self.background_watch) {
                p.unpark(hitl_id);
            }
            let decision = match waited {
                Ok(Ok(d)) => d,
                _ => {
                    self.approvals.lock().await.remove(hitl_id);
                    HitlDecision {
                        release: None,
                        allow: false,
                        reason: Some(TIMED_OUT.into()),
                        surface: None,
                        awaiting_human: false,
                        refusal_code: None,
                    }
                }
            };
            // Nor is a reviewer release, which has its own row (spec §7).
            // A timeout is not a human decision: recording it would deny the
            // next identical call without asking anyone. Only answers settle.
            let answered = decision.reason.as_deref() != Some(TIMED_OUT);
            if let (Some(s), true) = (
                self.store,
                answered && decision.release.is_none() && self.remember && !c.one_shot,
            ) {
                s.record(mur_common::hitl::HitlResponse {
                    reviewer_verdict: None,
                    hitl_id: hitl_id.clone(),
                    action_hash: c.action_hash.clone(),
                    allow: decision.allow,
                    reason: decision.reason.clone().unwrap_or_default(),
                    surface: decision
                        .surface
                        .clone()
                        .unwrap_or_else(|| mur_common::hitl::surface::UNKNOWN_SURFACE.into()),
                    issued_at: Some(chrono::Utc::now()),
                    label: Some(mur_common::hitl::label::decision_label(
                        &c.tool_name,
                        &c.tool_input,
                    )),
                })
                .await;
            }
            answers.note(&c.call_id, &decision);
            out.insert(c.call_id.clone(), decision);
        }
        out
    }

    /// Wait for one call's answer against the batch's shared deadline. On an
    /// attended gate (`background_watch`), stop counting when the turn is
    /// moved to the background (#2712) or when the ordinary timeout runs out
    /// unanswered (#2770): the call and every one after it (`rest`) park for a
    /// human instead of being denied. Only the parked deadline can elapse.
    async fn wait_one(
        &self,
        rx: &mut tokio::sync::oneshot::Receiver<HitlDecision>,
        wait: &mut Wait<'_>,
        rest: &[(String, PendingCall)],
    ) -> Result<
        Result<HitlDecision, tokio::sync::oneshot::error::RecvError>,
        tokio::time::error::Elapsed,
    > {
        loop {
            let Some(watch) = self.background_watch else {
                return tokio::time::timeout_at(wait.deadline, &mut *rx).await;
            };
            // Register for the signal before reading the flag, so a move to
            // the background between the two is not lost.
            let signal = watch.background_signal();
            let moved = signal.notified();
            tokio::pin!(moved);
            moved.as_mut().enable();
            if wait.escalated {
                // Already parked: only the client leaving can still shorten
                // the wait, to its disconnect cap.
                if let Some(cap) = watch.disconnect_cap(self.task_id) {
                    wait.deadline = wait.deadline.min(cap.into());
                }
                tokio::select! {
                    r = tokio::time::timeout_at(wait.deadline, &mut *rx) => return r,
                    () = &mut moved => continue,
                }
            }
            if watch.is_background(self.task_id) {
                self.escalate(watch, wait, rest, Escalation::Background)
                    .await;
                continue;
            }
            tokio::select! {
                r = tokio::time::timeout_at(wait.deadline, &mut *rx) => match r {
                    // An answer that landed in the same instant the clock ran
                    // out is an answer: settle it, park nothing.
                    Err(_) => match rx.try_recv() {
                        Ok(d) => return Ok(Ok(d)),
                        // #2770: nobody answered in time — park, keep waiting.
                        Err(_) => self.escalate(watch, wait, rest, Escalation::TimedOut).await,
                    },
                    answered => return answered,
                },
                () = &mut moved => {}
            }
        }
    }

    /// Turn the rest of this batch's wait into a parked one: list `rest` in
    /// `hitl/pending` for up to [`super::parked::BACKGROUND_PARK_MAX`] and
    /// tell the client the prompt's clock moved.
    async fn escalate(
        &self,
        watch: &super::parked::Parking,
        wait: &mut Wait<'_>,
        rest: &[(String, PendingCall)],
        why: Escalation,
    ) {
        wait.escalated = true;
        let park = watch.park_max_for(self.task_id);
        wait.deadline = tokio::time::Instant::now() + park;
        // Only calls nobody has answered yet: an answer takes the sender out
        // of `approvals` (under this lock) before it sends, so a later call
        // answered out of order is gone from the map and must not be listed
        // in `hitl/pending`, where it could never be answered again. The
        // check, the parking and the announcement happen under ONE hold of
        // the lock: released in between, an answer could land after the
        // check and the call would be listed or announced though already
        // settled (review of #2838).
        let waiting: Vec<&(String, PendingCall)> = {
            let pa = self.approvals.lock().await;
            let waiting: Vec<_> = rest
                .iter()
                .filter(|(id, _)| pa.contains_key(id))
                .inspect(|(id, call)| self.park_call(watch, id, call, park))
                .collect();
            // #2770: a timeout means whoever was at the terminal walked away;
            // reach them outside it. A move to the background (#2712) was the
            // user's own act and already announces its waiting calls.
            // Announced before the stream notice below, which can block on a
            // full channel nobody is reading. The write is one small inbox
            // file and never awaits, so holding the lock across it is brief.
            // A client that disconnected did not choose to leave either.
            let unchosen =
                why == Escalation::TimedOut || watch.disconnect_cap(self.task_id).is_some();
            if unchosen
                && !waiting.is_empty()
                && let Some(alert) = watch.alert()
            {
                #[cfg(test)]
                watch.before_announce();
                let labels: Vec<String> = waiting
                    .iter()
                    .map(|(_, c)| {
                        mur_common::hitl::label::decision_label(&c.tool_name, &c.tool_input)
                    })
                    .collect();
                let calls: Vec<_> = labels
                    .iter()
                    .map(|l| super::park_alert::Waiting { label: l })
                    .collect();
                alert.announce(wait.batch_id, &calls);
            }
            drop(pa);
            waiting
        };
        if waiting.is_empty() {
            return;
        }
        // The prompt already went out with the ordinary `timeout_ms`; a
        // client counting down to it would show these calls as expired while
        // they are in fact still waiting.
        let _ = self
            .notifier
            .send(serde_json::json!({
                "jsonrpc": "2.0",
                "method": APPROVAL_EXTENDED_METHOD,
                "params": {
                    "batch_id": wait.batch_id,
                    "task_id": self.task_id,
                    "hitl_ids": waiting.iter().map(|(id, _)| id).collect::<Vec<_>>(),
                    "timeout_ms": park.as_millis() as u64,
                    "reason": why.wire(),
                }
            }))
            .await;
    }
}

/// Why a wait was turned into a parked one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Escalation {
    /// The turn was moved to the background (#2712).
    Background,
    /// Nobody answered within the ordinary timeout (#2770).
    TimedOut,
}

/// `reason` of an [`APPROVAL_EXTENDED_METHOD`] notice: the ordinary timeout ran out.
pub const EXTENDED_REASON_TIMEOUT: &str = "timeout";
/// `reason` of an [`APPROVAL_EXTENDED_METHOD`] notice: the turn was moved to the background.
pub const EXTENDED_REASON_BACKGROUND: &str = "background";

impl Escalation {
    /// The `reason` the notice carries, so a client can tell a user's own
    /// move to the background from nobody answering (review of #2838).
    fn wire(self) -> &'static str {
        match self {
            Self::Background => EXTENDED_REASON_BACKGROUND,
            Self::TimedOut => EXTENDED_REASON_TIMEOUT,
        }
    }
}

/// #2712 / #2770: sent when still-waiting calls of an already-announced batch
/// are parked — their turn was moved to the background, or the ordinary
/// timeout ran out with nobody answering. Carries the new
/// `timeout_ms` for `hitl_ids`; a client that counted down to the original
/// one should now count to this instead.
pub const APPROVAL_EXTENDED_METHOD: &str = "tool/approval_extended";

/// The shared countdown of one [`BatchGate::ask`]. `escalated` = the wait is
/// already a parked one, so nothing is left to watch for.
struct Wait<'a> {
    batch_id: &'a str,
    deadline: tokio::time::Instant,
    escalated: bool,
}

fn remembered(allow: bool) -> HitlDecision {
    HitlDecision {
        release: None,
        allow,
        reason: Some(if allow {
            "approved earlier".into()
        } else {
            "denied earlier".into()
        }),
        surface: None,
        awaiting_human: false,
        refusal_code: None,
    }
}

/// Build the pending entry for one call. Separate so `task_runner` never
/// spells the hash itself.
pub fn pending(
    agent: &str,
    step_id: String,
    call: &crate::llm::ToolCallResult,
    risk: Option<mur_common::hitl::RiskTier>,
    origin: mur_common::hitl::startup_waiver::AskOrigin,
) -> PendingCall {
    PendingCall {
        risk,
        origin,
        call_id: call.call_id.clone(),
        step_id,
        action_hash: chat_action_hash(&call.tool_name, &call.input, agent),
        tool_name: call.tool_name.clone(),
        tool_input: call.input.clone(),
        one_shot: mur_common::hitl::tool_tier::pty::asks_every_time(
            &call.tool_name,
            Some(&call.input),
        ),
        static_risk: mur_common::hitl::tool_tier::classify(&call.tool_name, Some(&call.input)),
        detail: None,
        prompt: None,
        reviewer: ReviewerTriage::OutOfScope,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #2313: the tier-named rewrite of a timeout is still a timeout.
    #[test]
    fn a_tier_named_timeout_is_still_a_timeout() {
        let d = HitlDecision {
            release: None,
            allow: false,
            reason: Some("timed out: this call is Privileged-tier, …".into()),
            surface: None,
            awaiting_human: false,
            refusal_code: Some(mur_common::hitl::startup_waiver::TIER_NOT_WAIVED),
        };
        assert!(is_timeout(&d));
        assert!(!is_timeout(&HitlDecision { allow: true, ..d }));
    }

    fn call(id: &str) -> PendingCall {
        PendingCall {
            detail: None,
            prompt: None,
            call_id: id.into(),
            step_id: format!("step-{id}"),
            tool_name: "bash".into(),
            tool_input: serde_json::json!({ "command": id }),
            action_hash: format!("hash-{id}"),
            risk: None,
            one_shot: false,
            origin: Default::default(),
            static_risk: mur_common::hitl::RiskTier::Write,
            reviewer: ReviewerTriage::OutOfScope,
        }
    }

    /// Two gates on the SAME task, in flight at once, must not cross-answer.
    ///
    /// This is the property the MCP tool server depends on and the reason
    /// `2026-09-16-mur-tool-mcp-server-design.md` listed re-entrancy as an
    /// open question: an in-process turn resolves one batch at a time, but a
    /// spawned CLI issues each `tools/call` independently, so two batches for
    /// one task can be waiting together.
    ///
    /// It holds because the approvals map is keyed by a `hitl_id` minted per
    /// pending call inside `resolve`, not by `task_id` or `step_id` â and the
    /// lock is released before any await. The risk this guards against is a
    /// future key that looks more readable and is shared: keying by `task_id`
    /// would make these two gates answer each other, and nothing else in the
    /// suite would notice.
    #[tokio::test]
    async fn concurrent_gates_on_one_task_do_not_cross_answer() {
        let approvals: HitlApprovals = Default::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<serde_json::Value>(8);

        // Answer whatever arrives: `allow` iff the tool_input said so. Each
        // notification carries its own hitl_id, which is the whole point.
        let responder = {
            let approvals = approvals.clone();
            tokio::spawn(async move {
                let mut answered = 0;
                while let Some(n) = rx.recv().await {
                    let calls = n["params"]["calls"].as_array().cloned().unwrap_or_default();
                    for c in calls {
                        let hitl_id = c["hitl_id"].as_str().expect("hitl_id").to_string();
                        let want_allow = c["tool_input"]["command"] == "yes";
                        if let Some(sender) = approvals.lock().await.remove(&hitl_id) {
                            let _ = sender.send(HitlDecision {
                                release: None,
                                allow: want_allow,
                                reason: None,
                                surface: Some("test".into()),
                                awaiting_human: false,
                                refusal_code: None,
                            });
                            answered += 1;
                        }
                    }
                    if answered == 2 {
                        break;
                    }
                }
                answered
            })
        };

        // Same task_id on both â the collision case, not two unrelated tasks.
        let g1 = BatchGate {
            task_id: "task-1",
            timeout: Duration::from_secs(5),
            approvals: &approvals,
            notifier: &tx,
            store: None,
            remember: true,
            shim_trust: None,
            parking: None,
            background_watch: None,
            reviewer_registry: None,
        };
        let g2 = BatchGate {
            task_id: "task-1",
            timeout: Duration::from_secs(5),
            approvals: &approvals,
            notifier: &tx,
            store: None,
            remember: true,
            shim_trust: None,
            parking: None,
            background_watch: None,
            reviewer_registry: None,
        };
        let (a, b) = tokio::join!(g1.resolve(vec![call("yes")]), g2.resolve(vec![call("no")]));

        // Bounded: if a future change shares the key, one hitl_id never
        // arrives and the responder would otherwise wait forever. A guard
        // that hangs on regression is a guard that reports nothing.
        let answered = tokio::time::timeout(Duration::from_secs(5), responder)
            .await
            .expect("responder did not finish â a hitl_id was never delivered")
            .expect("responder panicked");
        assert_eq!(answered, 2);
        assert!(a["yes"].allow, "the allowing gate got the other's answer");
        assert!(!b["no"].allow, "the denying gate got the other's answer");
        assert!(
            approvals.lock().await.is_empty(),
            "every hitl_id should be consumed; a leak here grows unboundedly"
        );
    }

    /// #1600: the declared tier rides the wire â per call, and on the legacy
    /// top-level fields that plain mode reads â so every CLI gate decides on
    /// the same tier the runtime gated on. Absent = no rule declared one.
    #[tokio::test]
    async fn declared_risk_is_on_the_approval_request() {
        let approvals: HitlApprovals = Default::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<serde_json::Value>(8);
        let gate = BatchGate {
            task_id: "t",
            timeout: Duration::from_millis(50),
            approvals: &approvals,
            notifier: &tx,
            store: None,
            remember: true,
            shim_trust: None,
            parking: None,
            background_watch: None,
            reviewer_registry: None,
        };
        let mut risky = call("a");
        risky.risk = Some(mur_common::hitl::RiskTier::Destructive);
        let _ = gate.resolve(vec![risky, call("b")]).await;
        let n = rx.recv().await.expect("notification");
        assert_eq!(n["params"]["calls"][0]["risk"], "destructive");
        assert_eq!(n["params"]["risk"], "destructive", "legacy top-level field");
        assert!(n["params"]["calls"][1].get("risk").is_none());
    }

    /// Store that always remembers a deny and counts what is written to it.
    struct Remembers {
        records: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::hitl::store::DecisionStore for Remembers {
        async fn lookup(&self, _h: &str) -> Option<Settled> {
            Some(Settled::Deny)
        }
        async fn record(&self, _r: mur_common::hitl::HitlResponse) {
            self.records
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// #1783: a one-shot gate asks even when the store remembers a decision,
    /// and the human's answer is not written back as a standing decision.
    /// A remembering gate over the same store does neither.
    #[tokio::test]
    async fn one_shot_gate_always_asks_and_records_nothing() {
        let remembers = Arc::new(Remembers {
            records: Default::default(),
        });
        let store: Arc<dyn DecisionStore> = remembers.clone();
        for remember in [false, true] {
            let approvals: HitlApprovals = Default::default();
            let (tx, mut rx) = tokio::sync::mpsc::channel::<serde_json::Value>(8);
            let answerer = approvals.clone();
            let answer = tokio::spawn(async move {
                let Some(n) = rx.recv().await else {
                    return false;
                };
                let id = n["params"]["hitl_id"].as_str().unwrap().to_string();
                let tx = answerer.lock().await.remove(&id).unwrap();
                let _ = tx.send(HitlDecision {
                    release: None,
                    allow: true,
                    reason: None,
                    surface: Some("cli".into()),
                    awaiting_human: false,
                    refusal_code: None,
                });
                true
            });
            let gate = BatchGate {
                task_id: "t",
                timeout: Duration::from_secs(5),
                approvals: &approvals,
                notifier: &tx,
                store: Some(&store),
                remember,
                shim_trust: None,
                parking: None,
                background_watch: None,
                reviewer_registry: None,
            };
            let out = gate.resolve(vec![call("a")]).await;
            drop(tx);
            let asked = answer.await.unwrap();
            assert_eq!(asked, !remember, "remember={remember}");
            assert_eq!(out["a"].allow, !remember, "remember={remember}");
            if !remember {
                assert_eq!(
                    remembers.records.load(std::sync::atomic::Ordering::SeqCst),
                    0,
                    "a one-shot answer must not be recorded"
                );
            }
        }
    }
}
