use super::*;
use crate::executor::dag::TokenUsage;
use mur_agent_runtime::turn_ledger::{self, StopKind, TurnLedger};
use serde::Deserialize as _;

pub(super) fn build_synthesis_prompt(goal: &str, marker: &str, evidence: &str) -> String {
    format!(
        "You are the final synthesizer. Goal: {goal}\n\nWorker evidence:\n{evidence}\n\nWrite the final cited answer now. If you number your citations, end with a source list giving the URL for every number. Do not delegate or propose more work. If the evidence is insufficient, state the limitations explicitly but still finish with the convergence marker as the last non-blank line, alone exactly as:\n{marker}\n"
    )
}

/// Default for the fewest characters a router reply needs to count as a
/// report, used when the fleet sets no `loop.min_synthesis_chars`. Below it the
/// reply is a preamble ("let me read a few sources first") or nothing at all,
/// and stamping the convergence marker on it ends the run with an empty answer.
pub(super) const DEFAULT_MIN_SYNTHESIS_CHARS: usize = 200;

/// The threshold for `fleet`: its `loop.min_synthesis_chars`, else the default.
/// `0` disables the check.
pub(crate) fn min_synthesis_chars(fleet: &mur_common::fleet::Fleet) -> usize {
    fleet
        .loop_cfg
        .as_ref()
        .and_then(|l| l.min_synthesis_chars)
        .unwrap_or(DEFAULT_MIN_SYNTHESIS_CHARS)
}

/// Reports that may fail only for missing sources before the run gives up,
/// used when the fleet sets no `loop.max_unsourced_reports`. Each one already
/// includes a turn that asked for the sources by number.
const DEFAULT_MAX_UNSOURCED_REPORTS: u32 = 2;

/// The bound for `fleet`: its `loop.max_unsourced_reports`, else the default.
pub(super) fn max_unsourced_reports(fleet: &Fleet) -> u32 {
    fleet
        .loop_cfg
        .as_ref()
        .and_then(|l| l.max_unsourced_reports)
        .unwrap_or(DEFAULT_MAX_UNSOURCED_REPORTS)
}

/// Reports in a row that may be cut short before the run gives up. One can be
/// a lost connection; a report longer than the model's output limit is cut
/// every time, and each try pays for the members' work again.
pub(super) const MAX_CUT_REPORTS: u32 = 2;

/// What a synthesis turn left behind.
#[derive(Debug, Default)]
pub(super) struct Synthesis {
    /// What its turns used, by answering model.
    pub usage: TokenUsage,
    /// The citations of an otherwise complete report that have no source.
    /// Empty when the report was fine, or failed for another reason.
    pub missing: Vec<u32>,
    /// The report itself was cut short, so the run has only part of it.
    pub cut: bool,
    /// A report was due, but there is no saying whether it is whole: its turn
    /// failed or never ran, or it stopped for a reason this build cannot read.
    /// Not set when the run asks for no report.
    pub unjudged: bool,
}

/// Whether `reply` carries enough text to be a final answer, ignoring a
/// trailing marker line the router may have emitted on its own.
pub(super) fn is_substantive(reply: &str, marker: &str, min_chars: usize) -> bool {
    strip_marker_lines(reply, marker).trim().chars().count() >= min_chars
}

/// `reply` with every line that is exactly the marker removed.
fn strip_marker_lines(reply: &str, marker: &str) -> String {
    reply
        .lines()
        .filter(|line| line.trim() != marker)
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn finalize_synthesis(reply: &str, marker: &str) -> String {
    let mut lines: Vec<&str> = reply.lines().collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    if lines.last().is_some_and(|line| line.trim() == marker) {
        return lines.join("\n");
    }
    let body = lines.join("\n");
    if body.is_empty() {
        marker.to_string()
    } else {
        format!("{body}\n\n{marker}")
    }
}

/// The agent's last message in a finished task.
fn last_reply(task: &serde_json::Value) -> Option<&serde_json::Value> {
    let messages = task.get("messages")?.as_array()?;
    messages.iter().rev().find(|m| m["role"] == "agent")
}

pub(crate) fn extract_task_reply(task: &serde_json::Value) -> String {
    last_reply(task)
        .and_then(|m| m.get("parts").and_then(|p| p.as_array()))
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

/// `message/send` params for the synthesis turn.
///
/// Carries no `context.channel_id`: the receiver treats that as "this turn belongs to a
/// conversation channel" and demands a `channel_seq` with it, and a fleet channel is a
/// `FleetRun` channel, never a conversation. The reply is recorded on the fleet channel by
/// `record_synthesis`, not through the turn's context.
fn synthesis_params(prompt: &str) -> serde_json::Value {
    serde_json::json!({
        "message": { "role": "user", "parts": [{ "kind": "text", "text": prompt }] }
    })
}

/// The second and last ask: the same report, with the sources it left out.
fn build_sources_prompt(
    goal: &str,
    marker: &str,
    evidence: &str,
    report: &str,
    missing: &[u32],
) -> String {
    let missing = crate::cmd::fleet::citations::format_numbers(missing);
    format!(
        "You are the final synthesizer. Goal: {goal}\n\nYour report cites {missing} but never says what they point to, so it cannot be checked.\n\nYour report:\n{report}\n\nWorker evidence:\n{evidence}\n\nReturn the whole report again with a source list at the end, one line per number, as `[n] title, URL`. Take every URL from the worker evidence and never invent one; if a citation has no URL there, remove the number and say the claim is unsourced. Do not delegate or propose more work. End with the convergence marker as the last non-blank line, alone exactly as:\n{marker}\n"
    )
}

/// Two turns' usage as one, each model's share kept apart for pricing.
fn add_usage(a: TokenUsage, b: TokenUsage) -> TokenUsage {
    if a.is_zero() {
        return b;
    }
    if b.is_zero() {
        return a;
    }
    TokenUsage {
        input: a.input.saturating_add(b.input),
        output: a.output.saturating_add(b.output),
        by_model: [a.shares(), b.shares()].concat(),
        model_ref: b.model_ref.or(a.model_ref),
    }
}

/// How one router turn answered.
#[derive(Debug)]
pub(super) enum Reply {
    /// The model ended the turn itself.
    Whole(String),
    /// The turn was cut short (a lost connection, the output limit, a
    /// deadline): worth keeping, but neither a report nor a verdict.
    Cut(String),
    /// This build cannot read how the turn ended, as when a newer runtime
    /// gives a stop reason of its own. Like `Cut`, it ends nothing; unlike it,
    /// it is no evidence that the next one will be cut too.
    Unclear(String),
    /// The turn failed or was cancelled. What it streamed before that answers
    /// nothing.
    Failed,
}

/// Ask for the report through `ask` and decide whether it may end the run.
/// Returns the text to record, what the turns used, and what is unsourced.
///
/// The marker is what ends the loop, so a reply that is not a report must not
/// carry it: one that was cut short, one too thin to be an answer, or a
/// research report whose numbered citations point nowhere. The last is sent
/// back once, when `may_repair` still allows a paid turn; after that the run
/// goes on to another iteration.
///
/// `bill` gets each turn's usage as soon as it returns, so a first turn that
/// reaches the cost cap is seen by `may_repair`.
pub(super) fn compose_report(
    ask: &mut dyn FnMut(&str) -> Result<(Reply, TokenUsage)>,
    goal: &str,
    marker: &str,
    evidence: &str,
    min_chars: usize,
    may_repair: &dyn Fn() -> bool,
    bill: &dyn Fn(&TokenUsage),
) -> Result<(String, Synthesis)> {
    let mut ask = |prompt: &str| {
        let turn = ask(prompt)?;
        bill(&turn.1);
        anyhow::Ok(turn)
    };
    let (reply, mut usage) = ask(&build_synthesis_prompt(goal, marker, evidence))?;
    let mut raw = match reply {
        Reply::Whole(text) => text,
        // Its length proves nothing: the runtime's notice and settlement card
        // under a cut-off reply are longer than the shortest report.
        Reply::Cut(text) => {
            tracing::warn!("fleet loop: the synthesis was cut short; not converging");
            let synthesis = Synthesis {
                usage,
                cut: true,
                ..Default::default()
            };
            return Ok((strip_marker_lines(&text, marker), synthesis));
        }
        Reply::Unclear(text) => {
            tracing::warn!(
                "fleet loop: the synthesis stopped for a reason this version of mur cannot read; not converging"
            );
            let synthesis = Synthesis {
                usage,
                unjudged: true,
                ..Default::default()
            };
            return Ok((strip_marker_lines(&text, marker), synthesis));
        }
        Reply::Failed => {
            let synthesis = Synthesis {
                usage,
                unjudged: true,
                ..Default::default()
            };
            return Ok((String::new(), synthesis));
        }
    };
    if !is_substantive(&raw, marker, min_chars) {
        tracing::warn!(
            chars = raw.chars().count(),
            min = min_chars,
            "fleet loop: the synthesis is too thin to be a report; not converging"
        );
        let synthesis = Synthesis {
            usage,
            ..Default::default()
        };
        return Ok((strip_marker_lines(&raw, marker), synthesis));
    }
    let mut missing = unsourced_citations(&raw, marker);
    if !missing.is_empty() && may_repair() {
        let report = strip_marker_lines(&raw, marker);
        match ask(&build_sources_prompt(
            goal, marker, evidence, &report, &missing,
        )) {
            Ok((repaired, repair_usage)) => {
                usage = add_usage(usage, repair_usage);
                // A repair that is not known to be whole changes nothing.
                if let Reply::Whole(repaired) = repaired
                    && is_substantive(&repaired, marker, min_chars)
                {
                    // A repair that lost sources is worse than the first report.
                    let still_missing = unsourced_citations(&repaired, marker);
                    if still_missing.len() < missing.len() {
                        missing = still_missing;
                        raw = repaired;
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, "fleet loop: the turn asking for sources failed")
            }
        }
    }
    let reply = if missing.is_empty() {
        finalize_synthesis(&raw, marker)
    } else {
        tracing::warn!(
            ?missing,
            "fleet loop: the synthesis cites sources it never lists; not converging"
        );
        strip_marker_lines(&raw, marker)
    };
    let synthesis = Synthesis {
        usage,
        missing,
        ..Default::default()
    };
    Ok((reply, synthesis))
}

/// One router turn: how it answered, what it used, and the runtime's ledger of
/// it if it sent one. `Err` is a ledger this build cannot read.
fn ask_router(
    mur_home: &Path,
    fleet: &Fleet,
    prompt: &str,
) -> Result<(Reply, TokenUsage, Option<serde_json::Result<TurnLedger>>)> {
    let mut streamed = String::new();
    let task = crate::a2a_dial::dial_message_streaming(
        mur_home,
        fleet.router_or_concierge(),
        synthesis_params(prompt),
        |delta, thinking, _id| {
            if !thinking {
                streamed.push_str(delta);
            }
        },
        |_hitl| {},
        |_step| {},
    )?;
    let usage = crate::executor::dag::extract_usage(&task);
    if let Err(cause) = crate::cmd::agent::cli::stream::task_outcome(&task) {
        tracing::warn!(fleet = %fleet.name, %cause, "fleet loop: the router's turn failed");
        return Ok((Reply::Failed, usage, None));
    }
    let final_reply = extract_task_reply(&task);
    let text = if final_reply.trim().is_empty() {
        streamed
    } else {
        final_reply
    };
    let reply = judge(&task, text);
    let ledger = ledger_part(&task).map(|p| TurnLedger::deserialize(&p["data"]));
    Ok((reply, usage, ledger))
}

/// The part of the last reply that carries the turn's ledger.
fn ledger_part(task: &serde_json::Value) -> Option<&serde_json::Value> {
    let parts = last_reply(task)?["parts"].as_array()?;
    parts.iter().find(|p| p["mimeType"] == turn_ledger::MIME)
}

/// Did the model end this turn itself? A reply that was cut short may lack the
/// line that takes its DONE back, or most of its report. The runtime says why
/// a turn stopped in the ledger it attaches to the reply. A reply without a
/// ledger is whole unless the usage says it was truncated.
pub(super) fn judge(task: &serde_json::Value, text: String) -> Reply {
    let whole = match ledger_part(task) {
        Some(ledger) => match StopKind::deserialize(&ledger["data"]["stop"]) {
            Ok(stop) => stop.is_clean(),
            Err(_) => return Reply::Unclear(text),
        },
        None => task["usage"]["truncated"] != true,
    };
    if whole {
        Reply::Whole(text)
    } else {
        Reply::Cut(text)
    }
}

/// Run the router's synthesis turn and record its reply on the fleet channel.
///
/// The returned usage was already passed to `bill`. `Err` means the turn itself did not run
/// to a reply; a reply that could not be recorded is logged and still counted.
pub(super) fn synthesize_via_router(
    mur_home: &Path,
    fleet: &mur_common::fleet::Fleet,
    goal: &str,
    marker: &str,
    evidence: &str,
    may_repair: &dyn Fn() -> bool,
    bill: &dyn Fn(&TokenUsage),
) -> Result<Synthesis> {
    // Each turn is paid for once it returns: a synthesis that cannot be
    // written is a lost line, not a free turn (#2520).
    let (reply, synthesis) = compose_report(
        &mut |prompt| ask_router(mur_home, fleet, prompt).map(|(reply, usage, _)| (reply, usage)),
        goal,
        marker,
        evidence,
        min_synthesis_chars(fleet),
        may_repair,
        bill,
    )?;
    if reply.trim().is_empty() {
        return Ok(synthesis);
    }
    if let Err(error) = record_synthesis(mur_home, fleet, &reply) {
        tracing::warn!(
            fleet = %fleet.name,
            channel_id = %fleet.channel_id,
            tokens = synthesis.usage.total(),
            %error,
            "fleet loop: the synthesis could not be written; its turn is still billed"
        );
    }
    Ok(synthesis)
}

/// Write the router's synthesis to the fleet channel, as the router.
///
/// The line is the router's own (`Agent`, its key), but the head stays the
/// control plane's: with `router: orchestrator` the two are different keys,
/// and a head under the router's would strand every `System` write after it.
pub(super) fn record_synthesis(
    mur_home: &Path,
    fleet: &mur_common::fleet::Fleet,
    reply: &str,
) -> Result<ChannelEvent> {
    let svc = mur_channel::ChannelService::open(mur_home)?;
    crate::channel_writer::append_agent_line_router_sealed(
        &svc,
        mur_home,
        &fleet.channel_id,
        fleet.router_or_concierge(),
        mur_common::channel::EventKind::Message,
        serde_json::json!({ "text": reply }),
        None,
    )
}

/// Ask the router agent whether the goal is complete. Only the reply of a turn
/// the model finished counts, never its thinking: a router thinking aloud
/// ("maybe continue") has not answered yet.
pub(super) fn ask_router_done(
    mur_home: &Path,
    fleet: &Fleet,
    events: &[ChannelEvent],
) -> Result<bool> {
    let recent: String = events
        .iter()
        .rev()
        .take(8)
        .rev()
        .filter_map(|e| e.payload.get("text").and_then(|v| v.as_str()))
        .map(|t| format!("- {t}"))
        .collect::<Vec<_>>()
        .join("\n");
    let done_when = fleet
        .loop_cfg
        .as_ref()
        .map(|l| l.done_when.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("(none given — judge from the goal)");
    let prompt = format!(
        "You are the router for fleet '{}'.\nGoal: {}\nDone-criterion: {}\nRecent channel activity:\n{}\n\nIs the goal complete? Reply with exactly one word: DONE or CONTINUE.",
        fleet.name,
        fleet.goal,
        done_when,
        if recent.is_empty() {
            "(none yet)"
        } else {
            &recent
        },
    );
    let (reply, _, ledger) = ask_router(mur_home, fleet, &prompt)?;
    // A ledger that cannot be read may say that something is unfinished.
    let (reply, ledger) = match (reply, ledger.transpose()) {
        (Reply::Whole(text), Err(_)) => (Reply::Unclear(text), None),
        (reply, ledger) => (reply, ledger.unwrap_or_default()),
    };
    let done = says_done(&reply, ledger.as_ref());
    if !done {
        warn_if_done_not_taken(&fleet.name, &reply, ledger.as_ref());
    }
    Ok(done)
}

/// Longest part of a router's first line that goes in the log.
const LOGGED_VERDICT_CHARS: usize = 120;

/// Say why a reply that mentions DONE did not end the run. Without this the
/// extra iteration looks like the router asked for it. A plain CONTINUE did.
/// A failed turn was already logged by `ask_router`. The line is the model's
/// own text, so secrets are masked, before it is shortened: half a key no
/// longer looks like one.
pub(super) fn warn_if_done_not_taken(fleet: &str, reply: &Reply, ledger: Option<&TurnLedger>) {
    let (text, why) = match reply {
        Reply::Failed => return,
        Reply::Cut(text) => (text, "the reply was cut off"),
        Reply::Unclear(text) => (text, "this version of mur cannot read how the turn ended"),
        Reply::Whole(text) => (
            text,
            ledger
                .and_then(unfinished_work)
                .unwrap_or("DONE was not alone on the first line, or the reply took it back"),
        ),
    };
    let first = without_thinking(text).lines().next().unwrap_or_default();
    let mentions_done = first
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word.eq_ignore_ascii_case("done"));
    if mentions_done || !matches!(reply, Reply::Whole(_)) {
        let masked = mur_common::redact::redact_secrets(first);
        let masked = mur_common::redact::redact_credentials(&masked);
        let verdict: String = masked.chars().take(LOGGED_VERDICT_CHARS).collect();
        tracing::warn!(%fleet, %verdict, why, "fleet loop: the router's reply does not end the run");
    }
}

/// What the ledger says the turn left undone, if anything.
///
/// A tool that failed or was refused counts, even if the router got its answer
/// another way: the ledger cannot tell that from a DONE that rests on a check
/// that never passed, and one more iteration costs less than ending too early.
fn unfinished_work(ledger: &TurnLedger) -> Option<&'static str> {
    if !ledger.running().is_empty() {
        Some("a command is still running")
    } else if ledger.track_kept.is_some() || !ledger.promote_conflicts.is_empty() {
        Some("edits did not reach the project")
    } else if !ledger.blocked().is_empty() {
        Some("a tool failed or was refused in the router's turn")
    } else {
        None
    }
}

/// Is this turn the router's DONE?
///
/// The settlement card under a reply is the runtime's, so its words ("claims
/// above were not checked") must not take the router's DONE back. Only the
/// exact card this turn's ledger renders to is removed: a card the model wrote
/// itself, or one from a runtime that words it differently, is judged with the
/// reply. What the ledger says is unfinished still counts ([`unfinished_work`]).
pub(super) fn says_done(reply: &Reply, ledger: Option<&TurnLedger>) -> bool {
    let Reply::Whole(text) = reply else {
        return false;
    };
    let Some(ledger) = ledger else {
        return is_converged(text);
    };
    if unfinished_work(ledger).is_some() {
        return false;
    }
    let card = turn_ledger::render(ledger);
    is_converged(text.strip_suffix(card.as_str()).unwrap_or(text))
}

#[cfg(test)]
mod params_tests {
    use super::synthesis_params;

    #[test]
    fn synthesis_params_carry_no_channel_context() {
        let p = synthesis_params("write the report");
        assert!(p.get("context").is_none(), "{p}");
        assert_eq!(p["message"]["parts"][0]["text"], "write the report");
    }
}
