//! #2581 part 2: escalate after a denial, for the rest of the conversation.
//!
//! A reviewer refused `rm -rf`; the next turn re-ran the same delete as a
//! Python heredoc, which tiered `Write` and ran unasked. Text matching can
//! never see every spelling of a delete inside an interpreter, so once a
//! `Destructive` call has been refused, interpreter / shell calls tier
//! `Destructive` too — in that turn and every later turn of the same
//! conversation ([`DenialLedger`]), until the human approves the refused call.
//!
//! `mur pty send` is lifted like an interpreter, and a refused `send` is
//! recorded whatever its tier. While any refusal is open every `send` asks, to
//! any terminal: the same command can be typed in too many ways to look for
//! it, and what was allowed for a terminal must not run it.
//!
//! - Adds no prompt in a conversation where nothing was refused.
//! - Any refusal counts — a human's deny, a remembered deny, a safety hook's,
//!   and the fail-closed "approval required" a headless caller gets (the
//!   incident). What a hook always stops can never be allowed, so that one
//!   lasts as long as the conversation, and the question says so.
//! - The lift rides the same `raised` map as an intent raise, so the policy
//!   arm, the prompt's tier and `handle_tool_call` treat it exactly alike:
//!   it can turn an `Allow` into an ask, never an ask into an allow.
//!
//! [`DenialLedger`]: crate::task_runner::denial_ledger::DenialLedger

use std::collections::HashMap;

use mur_common::hitl::intent::command;
use mur_common::hitl::label::decision_label;
use mur_common::hitl::pty_grant::{only_send, sends_only};
use mur_common::hitl::surface::is_human_surface;
use mur_common::hitl::tool_tier::{escalates_after_denial, pty};
use mur_common::hitl::{APPROVAL_TTL_SECS, HASH_SHOWN, RiskTier};
use mur_common::pty_session::card::{masked_command, masked_line};
use mur_common::pty_session::keys::encode;
use mur_common::pty_session::terminals::visible;

use super::GuardedToolCall;
use crate::hitl::HitlDecision;
use crate::hitl::store::{Settled, chat_action_hash};
use crate::llm::{ToolCallResult, ToolResultEntry};
use crate::task_runner::approval_risk;
use crate::task_runner::denial_ledger::{Refusal, RefusedBy};
use crate::tools::guarded::hook_gate::refused_by;
use crate::tools::guarded::lock_terminals;
use crate::tools::{DenialScope, ToolStatus};

/// The tier at and above which a refusal is recorded, and the tier an
/// interpreter call is lifted to while a record is open.
const ARMING_TIER: RiskTier = RiskTier::Destructive;

/// Hashed in place of a tool name, so no call to a real tool has the same key.
const SEND_KEY: &str = "bash:pty-send";

/// Longest refused command a question quotes, in `char`s.
const QUOTE_MAX_CHARS: usize = 120;
/// Ends a quote whose masked part may be code: the person must not read it as
/// the whole command.
const PART_HIDDEN: &str = " (part of it is hidden and may run something)";

const SECS_PER_DAY: i64 = 24 * 60 * 60;

/// Marks a call that nobody refused but that is not run either.
const WITHHELD: &str = "sent_with_refused_call";

/// What the agent is told about it.
const NOT_RUN: &str = "not run, because another call in the same response was not allowed";

impl GuardedToolCall {
    /// `raised` plus [`ARMING_TIER`] for the calls an open refusal lifts.
    /// Most-restrictive-wins where both apply.
    pub(super) async fn lift_after_denial(
        &self,
        task_id: &str,
        calls: &[ToolCallResult],
        mut raised: HashMap<String, RiskTier>,
    ) -> HashMap<String, RiskTier> {
        let open = self.open_refusals(task_id).await;
        // Marked even when the tier is there already: the `--no-hitl` waiver
        // settles a `Destructive` call, never a raised one, and must not run
        // what a person refused.
        for c in calls.iter().filter(|c| lifted(&open, c)) {
            let lift = raised.entry(c.call_id.clone()).or_insert(ARMING_TIER);
            *lift = (*lift).max(ARMING_TIER);
        }
        raised
    }

    /// Record every call `out` refuses whose gated tier is at least
    /// [`ARMING_TIER`], and every refused `mur pty send`; close the record of
    /// each call a person allowed. `intent` is the tiers without the lift
    /// above, so a `send ls` refused while one is open is no refused delete.
    pub(super) fn arm_denial_escalation(
        &self,
        task_id: &str,
        calls: &[ToolCallResult],
        intent: &HashMap<String, RiskTier>,
        raised: &HashMap<String, RiskTier>,
        out: &HashMap<String, HitlDecision>,
    ) {
        for c in calls {
            let Some(d) = out.get(&c.call_id) else {
                continue;
            };
            if d.allow {
                // A one-shot answer is in no store, so it is seen only here.
                // A waiver and a remembered answer carry no surface.
                if by_person(d) {
                    self.denial_ledger.clear(task_id, &[self.refusal_key(c)]);
                }
                continue;
            }
            let send = is_send(c);
            let tiers = if send { intent } else { raised };
            let arms = self.gated_tier(c, tiers).is_some_and(|t| t >= ARMING_TIER);
            if !arms && !send {
                continue;
            }
            tracing::info!(
                agent = %self.agent_name,
                task_id,
                tool = %c.tool_name,
                lifts_others = arms,
                "call refused; it keeps asking until it is approved"
            );
            self.denial_ledger.record(
                task_id,
                Refusal {
                    key: self.refusal_key(c),
                    lifts_others: arms,
                    what: self.quoted(c),
                    by: refused_by(d),
                },
            );
        }
    }

    /// Every call of a response is decided before any of them runs, so a call
    /// the refusal lifts would still run after the no when the policy, a waiver
    /// or an earlier answer had let it through. It is withheld, not asked
    /// about, because the refused call ends the turn. Nothing is recorded:
    /// nobody refused it.
    pub(super) fn withhold_lifted(
        &self,
        task_id: &str,
        calls: &[ToolCallResult],
        out: &mut HashMap<String, HitlDecision>,
    ) {
        if out.values().all(|d| d.allow) {
            return;
        }
        let open = self.denial_ledger.open(task_id);
        for c in calls.iter().filter(|c| lifted(&open, c)) {
            // No decision means the policy lets it run.
            let unasked = out.get(&c.call_id).is_none_or(|d| d.allow && !by_person(d));
            if unasked {
                out.insert(c.call_id.clone(), withheld());
            }
        }
    }

    /// The refusals still open for this turn. Records the human has since
    /// approved (an allow for that hash in the decision store) are closed
    /// here first, so the rest of the conversation inherits only what is left.
    async fn open_refusals(&self, task_id: &str) -> Vec<Refusal> {
        let mut open = self.denial_ledger.open(task_id);
        let Some(store) = &self.decision_store else {
            return open;
        };
        let mut approved = Vec::new();
        for r in &open {
            if store.lookup(&r.key).await == Some(Settled::Allow) {
                approved.push(r.key.clone());
            }
        }
        if !approved.is_empty() {
            self.denial_ledger.clear(task_id, &approved);
            open.retain(|r| !approved.contains(&r.key));
        }
        open
    }

    /// What a refusal and its approval are matched on. For a command that
    /// only types into terminals and looks at them, that is the bytes typed
    /// and which terminal: its name may have changed since. For anything
    /// else, the hash the decision store keys its answers on.
    fn refusal_key(&self, c: &ToolCallResult) -> String {
        let sends = command(&c.tool_name, Some(&c.input)).and_then(sends_only);
        let Some(sends) = sends else {
            return chat_action_hash(&c.tool_name, &c.input, &self.agent_name);
        };
        let seen = lock_terminals(&self.terminals);
        let parts: Vec<_> = sends
            .iter()
            .map(|s| {
                let terminal = seen.first_name(&s.name).unwrap_or(&s.name);
                // `Up` depends on the terminal's mode; the text `^[[A` does not.
                let bytes = [false, true].map(|mode| encode(&s.keys, s.literal, mode));
                (terminal, bytes)
            })
            .collect();
        chat_action_hash(
            SEND_KEY,
            &serde_json::json!({ "pty_send": parts }),
            &self.agent_name,
        )
    }

    /// Why `c` asks, when that is a refusal still open, and which one. A
    /// hook's comes first: allowing the others does not end the questions.
    pub(super) async fn refusal_note(&self, task_id: &str, c: &ToolCallResult) -> Option<String> {
        if !is_send(c) {
            return None;
        }
        let open = self.denial_ledger.open(task_id);
        let newest = open.iter().rev();
        let shown = newest
            .clone()
            .find(|r| r.by != RefusedBy::Approval)
            .or(newest.clone().next())?;
        let (why, end) = match shown.by {
            RefusedBy::Rule => (
                "A safety rule stopped an earlier request",
                "you start a new conversation, or the rule lets that request through and you \
                 allow it",
            ),
            RefusedBy::FailedCheck => (
                "MUR could not run its safety check on an earlier request",
                "you start a new conversation, or the check works again and you allow that \
                 request",
            ),
            RefusedBy::Approval => (
                "An earlier request was not allowed",
                "you allow that request or start a new conversation",
            ),
        };
        // Whoever refused it last, an earlier no may be remembered as well.
        let remembered = match self.forget_command(task_id, shown).await {
            Some(forget) => {
                let days = APPROVAL_TTL_SECS / SECS_PER_DAY;
                match shown.by {
                    RefusedBy::Approval => format!(
                        " MUR remembers your no to that request for {days} days and does not ask \
                         about it in that time, unless you run `{forget}`."
                    ),
                    // Forgetting the no does not get past the rule or the check.
                    RefusedBy::Rule | RefusedBy::FailedCheck => format!(
                        " MUR also remembers your no to that request for {days} days and does \
                         not ask about it in that time. Running `{forget}` removes that no, but \
                         does not get past a safety rule or a failed check."
                    ),
                }
            }
            None => String::new(),
        };
        let count = match open.len() {
            1 => String::new(),
            n => format!(" This is 1 of {n} such requests; each one counts."),
        };
        Some(format!(
            "{why}, so MUR asks before typing anything into a terminal until {end}.{remembered}{count} \
             Refused: {}",
            shown.what
        ))
    }

    /// What makes MUR ask about `r` again, when the decision store would
    /// answer it with the person's earlier no. A one-shot turn takes no
    /// answer from the store, so there it asks anyway.
    async fn forget_command(&self, task_id: &str, r: &Refusal) -> Option<String> {
        if self.one_shot_approvals.lock().await.contains(task_id) {
            return None;
        }
        let store = self.decision_store.as_ref()?;
        if store.lookup(&r.key).await != Some(Settled::Deny) {
            return None;
        }
        let hash = r.key.get(..HASH_SHOWN).unwrap_or(&r.key);
        Some(format!("mur agent hitl {} forget {hash}", self.agent_name))
    }

    /// `c` as a later question names it. The text is the agent's, so it is
    /// masked, then escaped, and only then cut: a cut secret is not recognised.
    pub(crate) fn quoted(&self, c: &ToolCallResult) -> String {
        let Some(cmd) = command(&c.tool_name, Some(&c.input)) else {
            // The label is cut already, so the fields it reads are masked first.
            let mut input = c.input.clone();
            for v in input
                .as_object_mut()
                .into_iter()
                .flat_map(|o| o.values_mut())
            {
                if let serde_json::Value::String(s) = v {
                    *s = self.masked(std::mem::take(s));
                }
            }
            return visible(&decision_label(&c.tool_name, &input));
        };
        let mask = |s: &str| self.masked(s.to_owned());
        let (shown, mut end) = match only_send(cmd) {
            Some(send) => {
                // The name is the agent's too: it may not push out the command.
                let name = cut(masked_command(&send.name, mask).text, QUOTE_MAX_CHARS / 2);
                (masked_line(&send, mask), format!(" (in {name})"))
            }
            None => (masked_command(cmd, mask), String::new()),
        };
        if shown.hides_code {
            end.push_str(PART_HIDDEN);
        }
        let room = QUOTE_MAX_CHARS.saturating_sub(end.chars().count());
        format!("{}{end}", cut(shown.text, room))
    }

    /// The tier the gate asked about for `c` — the same `approval_risk ∨
    /// lift` the pending prompt carries.
    fn gated_tier(
        &self,
        c: &ToolCallResult,
        raised: &HashMap<String, RiskTier>,
    ) -> Option<RiskTier> {
        approval_risk(&self.tools_policy, &c.tool_name, Some(&c.input))
            .max(raised.get(&c.call_id).copied())
    }
}

/// `s` in at most `max` `char`s, the `…` that marks a cut included.
fn cut(s: String, max: usize) -> String {
    if s.chars().count() <= max {
        return s;
    }
    let kept: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{kept}…")
}

fn by_person(d: &HitlDecision) -> bool {
    d.surface.as_deref().is_some_and(is_human_surface)
}

fn withheld() -> HitlDecision {
    HitlDecision {
        release: None,
        allow: false,
        reason: Some(NOT_RUN.into()),
        surface: None,
        awaiting_human: false,
        refusal_code: Some(WITHHELD),
    }
}

/// The result of a withheld call. An error would end the turn here, and the
/// call a person did refuse would never be reported.
pub(super) fn withheld_result(c: &ToolCallResult, d: &HitlDecision) -> Option<ToolResultEntry> {
    (d.refusal_code == Some(WITHHELD)).then(|| ToolResultEntry {
        call_id: c.call_id.clone(),
        content: NOT_RUN.into(),
        is_error: true,
        status: ToolStatus::Denied {
            detail: NOT_RUN.into(),
            scope: DenialScope::Action,
        },
        images: Vec::new(),
    })
}

/// Does one of the `open` refusals lift `c`? Any of them lifts every `mur pty
/// send`, and every interpreter call unless only a `send` was refused.
fn lifted(open: &[Refusal], c: &ToolCallResult) -> bool {
    (!open.is_empty() && is_send(c))
        || (open.iter().any(|r| r.lifts_others)
            && escalates_after_denial(&c.tool_name, Some(&c.input)))
}

fn is_send(c: &ToolCallResult) -> bool {
    command(&c.tool_name, Some(&c.input)).is_some_and(pty::sends)
}
