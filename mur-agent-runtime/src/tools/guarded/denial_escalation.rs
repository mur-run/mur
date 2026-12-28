//! #2581 part 2: escalate after a denial, for the rest of the conversation.
//!
//! A reviewer refused `rm -rf`; the next turn re-ran the same delete as a
//! Python heredoc, which tiered `Write` and ran unasked. Text matching can
//! never see every spelling of a delete inside an interpreter, so once a
//! `Destructive` call has been refused, interpreter / shell calls tier
//! `Destructive` too — in that turn and every later turn of the same
//! conversation ([`DenialLedger`]), until the human approves the refused call.
//!
//! `mur pty send` is lifted like an interpreter, and every refused `send` is
//! recorded, whatever its tier: an answer for the terminal must not later run
//! the one input a person said no to. Asking again and approving are matched
//! differently on purpose. Any command in common asks, however it is written
//! or chained; only the same bytes to the same terminal are an approval.
//!
//! - Adds no prompt in a conversation where nothing was refused.
//! - Any refusal counts — a human's deny, a remembered deny, and the
//!   fail-closed "approval required" a headless caller gets (the incident).
//! - The lift rides the same `raised` map as an intent raise, so the policy
//!   arm, the prompt's tier and `handle_tool_call` treat it exactly alike:
//!   it can turn an `Allow` into an ask, never an ask into an allow.
//!
//! [`DenialLedger`]: crate::task_runner::denial_ledger::DenialLedger

use std::collections::HashMap;

use mur_common::hitl::RiskTier;
use mur_common::hitl::intent::command;
use mur_common::hitl::pty_grant::sends_only;
use mur_common::hitl::surface::is_human_surface;
use mur_common::hitl::tool_tier::{classify, escalates_after_denial, pty};
use mur_common::pty_session::command::{Send, possible_sends};
use mur_common::pty_session::input::commands_of;
use mur_common::pty_session::keys;
use mur_common::pty_session::name::SessionName;

use super::GuardedToolCall;
use crate::hitl::HitlDecision;
use crate::hitl::store::{Settled, chat_action_hash};
use crate::llm::ToolCallResult;
use crate::task_runner::approval_risk;
use crate::task_runner::denial_ledger::{Refusal, TypedCommand};
use crate::tools::guarded::lock_terminals;

/// The tier at and above which a refusal is recorded, and the tier an
/// interpreter call is lifted to while a record is open.
const ARMING_TIER: RiskTier = RiskTier::Destructive;

/// Hashed in place of a tool name, so no call to a real tool has the same key.
const SEND_KEY: &str = "bash:pty-send";

/// A terminal's name without its suffix, and the command it was started with
/// when this runtime saw that.
type Terminal = (String, Option<String>);

impl GuardedToolCall {
    /// `raised` plus [`ARMING_TIER`] for the calls an open refusal lifts:
    /// every interpreter call and `mur pty send`, or only the refused `send`
    /// itself. Most-restrictive-wins where both apply.
    pub(super) async fn lift_after_denial(
        &self,
        task_id: &str,
        calls: &[ToolCallResult],
        mut raised: HashMap<String, RiskTier>,
    ) -> HashMap<String, RiskTier> {
        let open = self.open_refusals(task_id).await;
        if open.is_empty() {
            return raised;
        }
        let lifts_others = open.iter().any(|r| r.lifts_others);
        for c in calls {
            // Marked even when the tier is there already: the `--no-hitl`
            // waiver settles a `Destructive` call, never a raised one, and
            // must not run what a person refused.
            let refused_send = is_send(c) && {
                let key = self.refusal_key(c);
                let typed = self.typed_commands(c);
                open.iter().any(|r| {
                    r.key == key || r.typed.iter().any(|a| typed.iter().any(|b| a.may_be(b)))
                })
            };
            if refused_send
                || (lifts_others
                    && escalates_after_denial(&c.tool_name, Some(&c.input))
                    && classify(&c.tool_name, Some(&c.input)) < ARMING_TIER)
            {
                let lift = raised.entry(c.call_id.clone()).or_insert(ARMING_TIER);
                *lift = (*lift).max(ARMING_TIER);
            }
        }
        raised
    }

    /// Record every call `out` refuses whose gated tier is at least
    /// [`ARMING_TIER`], and every refused `mur pty send`; close the record of
    /// each call a person allowed. `intent` is the tiers without the lift
    /// above, so refusing `send ls` while one is open starts nothing new.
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
                if d.surface.as_deref().is_some_and(is_human_surface) {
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
                    typed: self.typed_commands(c),
                },
            );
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

    /// What an approval of a refused call is matched on. For a command that
    /// only types into terminals and looks at them, that is the bytes typed
    /// and which terminal: its name may have changed since. For anything
    /// else, the hash the decision store keys its answers on.
    fn refusal_key(&self, c: &ToolCallResult) -> String {
        let sends = command(&c.tool_name, Some(&c.input)).and_then(sends_only);
        let Some(sends) = sends else {
            return chat_action_hash(&c.tool_name, &c.input, &self.agent_name);
        };
        let terminals = lock_terminals(&self.terminals);
        let mut parts: Vec<(Terminal, Vec<u8>)> = Vec::new();
        for s in &sends {
            let terminal = SessionName::parse(&s.name)
                .zip(terminals.started_with(&s.name))
                .map_or_else(
                    || (s.name.clone(), None),
                    |(n, cmd)| (n.stem().to_owned(), Some(cmd.to_owned())),
                );
            let bytes = keys::encode(&s.keys, s.literal, false);
            match parts.last_mut() {
                Some((last, typed)) if *last == terminal => typed.extend(bytes),
                _ => parts.push((terminal, bytes)),
            }
        }
        self.send_hash(&serde_json::json!({ "pty_send": parts }))
    }

    /// Every command the `send`s in `c` may run, each `send` read on its own
    /// and together with the others to that terminal: two may type one line.
    fn typed_commands(&self, c: &ToolCallResult) -> Vec<TypedCommand> {
        let mut texts: Vec<(Option<String>, String)> = Vec::new();
        let mut whole: HashMap<Option<String>, String> = HashMap::new();
        for args in command(&c.tool_name, Some(&c.input))
            .map(possible_sends)
            .unwrap_or_default()
        {
            let Some(send) = Send::parse(&args) else {
                continue;
            };
            let terminal = SessionName::parse(&send.name).map(|n| n.stem().to_owned());
            let text = pty::typed_text(&send);
            whole.entry(terminal.clone()).or_default().push_str(&text);
            texts.push((terminal, text));
        }
        texts.extend(whole);
        let mut out: Vec<TypedCommand> = Vec::new();
        for (terminal, text) in texts {
            for typed in commands_of(&text) {
                let t = TypedCommand {
                    terminal: terminal.clone(),
                    hash: self.send_hash(&serde_json::json!({ "command": typed })),
                };
                if !out.contains(&t) {
                    out.push(t);
                }
            }
        }
        out
    }

    fn send_hash(&self, what: &serde_json::Value) -> String {
        chat_action_hash(SEND_KEY, what, &self.agent_name)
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

fn is_send(c: &ToolCallResult) -> bool {
    command(&c.tool_name, Some(&c.input)).is_some_and(pty::sends)
}
