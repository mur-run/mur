//! The --plain non-TUI path, moved out of `mod.rs` for CLAUDE.md §4's
//! 800-line rule.

use super::*;
use mur_common::hitl::surface::{AUTO_SURFACE, CLI_SURFACE};

/// Pipe-safe fallback: read a line from stdin, stream the reply as plain text to
/// stdout, repeat. No ANSI, no TUI. Threads conversation context across turns.
///
/// A message that gets no reply is reported on stderr and the lines after it
/// are still sent. Piped input then ends in an error, so a script sees a
/// non-zero exit (#3089); a person at the prompt has already read it.
pub(super) fn run_plain(
    home: &Path,
    agent: &str,
    auto: bool,
    auto_reads: bool,
    interactive: bool,
) -> Result<()> {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::io::Write as _;
    let out2 = RefCell::new(io::stdout());
    let mut context: Option<String> = None;
    let cwd = std::env::current_dir().ok();
    let (pricing, book) = load_pricing(home, agent);
    // Registry key of the model that answered the previous turn, as
    // `App::answered_key` (`turn_price::fallback_notice_once`).
    let mut answered_key: Option<String> = None;
    // Tools the operator granted with `[a]` this session. Plain mode had no
    // such set, so `[a]lways` approved exactly one call — the prompt said one
    // thing and the code did another.
    let session_allow: RefCell<std::collections::HashSet<String>> =
        RefCell::new(Default::default());
    // One denial notice per (server, host) per session, as in the TUI.
    let egress_seen: RefCell<super::egress_denied::EgressChips> = RefCell::new(Default::default());

    let mut messages = 0usize;
    let mut unanswered = 0usize;

    loop {
        // Lock only per-read so a HITL callback (Task 3) can read stdin
        // mid-turn. A `/command` is held back here, never dialled (#2563).
        let next = super::plain_line::next_message(
            |buf| io::stdin().lock().read_line(buf),
            || {
                if interactive {
                    let _ = write!(out2.borrow_mut(), "you › ");
                    let _ = out2.borrow_mut().flush();
                }
            },
            &mut io::stderr(),
        )?;
        let Some(text) = next else {
            break; // EOF (Ctrl-D / end of pipe) or `/quit`
        };
        messages += 1;
        // Same Required-budget gate as the TUI (plan §9). The runtime injects
        // Required unconditionally, so a non-TTY send would otherwise be the
        // one path that silently overruns the reservation.
        if let Some(overlay) = memory_cmds::required_budget_block(home, agent) {
            eprintln!("{overlay}");
            unanswered += 1;
            continue;
        }
        let task_id = uuid::Uuid::now_v7().to_string();
        // Plain mode persists nothing to a channel, so it names none.
        let params = build_params(
            &text,
            &task_id,
            context.as_deref(),
            None,
            cwd.as_deref(),
            None,
        );
        let streamed = Cell::new(false);
        // Track step_id → name from Started events so Completed can print the name.
        let step_names: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());

        let result = crate::a2a_dial::dial_message_streaming(
            home,
            agent,
            params,
            |delta, thinking, _task_id| {
                if !thinking {
                    streamed.set(true);
                    let _ = write!(out2.borrow_mut(), "{}", super::scrub::scrub_str(delta));
                    let _ = out2.borrow_mut().flush();
                }
            },
            // A runtime gating several calls in one step sends them together,
            // and waits for an answer to each.
            |params| {
                for hitl in stream::gated_calls(&params) {
                    let id = hitl
                        .get("hitl_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let tool = hitl
                        .get("tool_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("tool");
                    // Second element is the audit attribution: only the interactive
                    // branch has a human at the keyboard, so every other branch says
                    // "auto" rather than claiming someone answered.
                    // #008: the same ceiling as the TUI (`stream_handler.rs`) and
                    // as gate A. Plain mode is where unattended runs live, so the
                    // hole was widest here: `--auto` is the default, and nothing
                    // asked what the call actually was. Above the ceiling there is
                    // no standing authority to lean on — a human at the keyboard
                    // may still answer, and a non-interactive run fails closed.
                    // #1600: the declared `risk:` raises it, exactly as `HitlRequest::tier`.
                    let (tier, within_ceiling) = stream::call_tier(hitl);
                    let (allow, surface) = if auto && within_ceiling {
                        eprintln!(
                            "[non-interactive: auto-approving tool-approval request (default; --ask to deny)]"
                        );
                        (true, AUTO_SURFACE)
                    } else if within_ceiling
                        && auto_reads
                        && bash_class::is_readonly_call(tool, hitl.get("tool_input"))
                    {
                        // Same lane as the TUI, same classifier. This mode used to
                        // ignore the flag outright, so the identical flag
                        // behaved differently depending on how the CLI was started
                        // — and plain mode is exactly where unattended runs live.
                        eprintln!(
                            "  [auto-approved read-only {} (read lane)]",
                            super::scrub::scrub_str(tool)
                        );
                        (true, AUTO_SURFACE)
                    } else if within_ceiling && session_allow.borrow().contains(tool) {
                        eprintln!(
                            "  [auto-approved {} (session allow)]",
                            super::scrub::scrub_str(tool)
                        );
                        (true, AUTO_SURFACE)
                    } else if let Some(k) = dest::grant_for(tool, hitl.get("tool_input"), tier)
                        .key()
                        .filter(|k| session_allow.borrow().contains(k))
                    {
                        // Same key the TUI row stores: a scope the operator
                        // granted with [a], never a tier (`dest::grant_for`).
                        eprintln!(
                            "  [auto-approved {} (session grant: {})]",
                            super::scrub::scrub_str(tool),
                            super::scrub::scrub_str(&k)
                        );
                        (true, AUTO_SURFACE)
                    } else if interactive {
                        // Outer loop releases stdin lock between reads (Task 2), so
                        // we can safely acquire a fresh lock here to prompt the user.
                        let mut o = io::stdout();
                        if !within_ceiling {
                            // Name the tier, or the operator sees an auto session
                            // stop for no visible reason and learns to hit [y].
                            let _ = writeln!(o, "  [{tier:?} — above the auto ceiling, asking]");
                        }
                        let _ = write!(o, "  tool approval:\n{}", stream::call_text(hitl));
                        let _ = write!(o, "  [y]es / [a]lways / [n]o? ");
                        let _ = o.flush();
                        let mut ans = String::new();
                        let _ = io::stdin().lock().read_line(&mut ans);
                        let allowed = match ans.trim().chars().next() {
                            // [a] now means what it says. It used to approve just
                            // this one call while the prompt promised "always".
                            Some('a' | 'A') => {
                                // Store what the grant actually covers (a scope, or
                                // the tool name within the ceiling). Storing the
                                // bare tool name above the ceiling was a promise
                                // the lookup could never keep.
                                match dest::grant_for(tool, hitl.get("tool_input"), tier).key() {
                                    Some(k) => {
                                        let _ = writeln!(
                                            o,
                                            "  [won't ask again this session for {}]",
                                            super::scrub::scrub_str(&k)
                                        );
                                        session_allow.borrow_mut().insert(k);
                                    }
                                    None => {
                                        let _ = writeln!(
                                            o,
                                            "  [approved once — this call can't be remembered]"
                                        );
                                    }
                                }
                                true
                            }
                            Some('y' | 'Y') => true,
                            _ => false,
                        };
                        (allowed, CLI_SURFACE)
                    } else if !within_ceiling {
                        eprintln!(
                            "[non-interactive: denying {tier:?} tool call — above the auto ceiling, which no session grant raises]"
                        );
                        (false, AUTO_SURFACE)
                    } else {
                        eprintln!(
                            "[non-interactive: auto-denying tool-approval request (--ask; drop it to allow)]"
                        );
                        (false, AUTO_SURFACE)
                    };
                    let shown = mur_common::hitl::shown::of_call(hitl);
                    if let Err(e) = crate::a2a_dial::dial_answer(
                        home,
                        agent,
                        mur_common::hitl::TOOL_HITL_RESPOND_METHOD,
                        stream::hitl_respond_params(&id, allow, surface, &shown),
                    ) {
                        // Unsaid, the turn just hangs until the approval times out.
                        let note = undelivered_note(tool, &format!("{e:#}"));
                        eprintln!("  [{}]", super::scrub::scrub_str(&note));
                    }
                }
            },
            |step| {
                use crate::a2a_dial::StepEvent;
                match step {
                    StepEvent::Started {
                        step_id,
                        name,
                        args,
                        ..
                    } => {
                        // Derive a short arg hint: prefer "command" arg, else JSON.
                        let hint_raw = args
                            .get("command")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| args.to_string());
                        let hint: String = hint_raw.chars().take(PLAIN_STEP_HINT_MAX).collect();
                        step_names
                            .borrow_mut()
                            .insert(step_id.clone(), name.clone());
                        let _ = writeln!(
                            out2.borrow_mut(),
                            "→ {} {}",
                            super::scrub::scrub_str(&name),
                            super::scrub::scrub_str(&hint)
                        );
                        let _ = out2.borrow_mut().flush();
                    }
                    StepEvent::Completed {
                        step_id,
                        ok,
                        duration_ms,
                        ..
                    } => {
                        let glyph = if ok { '✔' } else { '✗' };
                        let name = step_names
                            .borrow()
                            .get(&step_id)
                            .cloned()
                            .unwrap_or_default();
                        let _ = writeln!(
                            out2.borrow_mut(),
                            "{glyph} {} · {duration_ms}ms",
                            super::scrub::scrub_str(&name)
                        );
                        let _ = out2.borrow_mut().flush();
                    }
                    // Plain mode has already printed the row by the time the
                    // count arrives; it cannot be edited in place.
                    StepEvent::Tokens { .. } => {}
                    // The reviewer never runs in plain mode.
                    StepEvent::ReviewerReleased { .. } => {}
                    StepEvent::Queued { queued, .. } => {
                        if queued {
                            let _ = writeln!(
                                out2.borrow_mut(),
                                "⏳ queued — an earlier turn in this conversation is still running"
                            );
                            let _ = out2.borrow_mut().flush();
                        }
                    }
                    StepEvent::ApprovalExtended { .. } => {
                        let _ = writeln!(
                            out2.borrow_mut(),
                            "⏸ approval still waiting (parked, not denied) — \
                             see it with `{}`",
                            mur_common::hitl::pending_command(&super::scrub::scrub_str(agent))
                        );
                        let _ = out2.borrow_mut().flush();
                    }
                    // No chips in plain mode: the text form carries the command.
                    StepEvent::EgressDenied(ev) => {
                        if !egress_seen.borrow_mut().first_notice(&ev) {
                            return;
                        }
                        let _ = writeln!(
                            out2.borrow_mut(),
                            "⚠ {}",
                            super::scrub::scrub_str(&super::egress_denied::text_fallback(&ev))
                        );
                        let _ = out2.borrow_mut().flush();
                    }
                }
            },
        );
        let outcome = result
            .map_err(|e| format!("{e:#}"))
            .and_then(|task| stream::task_outcome(&task).map(|reply| (task, reply)));
        match outcome {
            Ok((task, (reply, tid))) => {
                // Fall back to the final reply if the agent didn't stream deltas.
                if !streamed.get() && !reply.trim().is_empty() {
                    write!(out2.borrow_mut(), "{}", super::scrub::scrub_str(&reply))?;
                }
                writeln!(out2.borrow_mut())?;
                // Usage footer: total tokens + cost (reuse footer helpers).
                if let Some(usage) = task.get("usage") {
                    // Say when the runtime fell back, as the TUI does.
                    if let Some(n) =
                        super::turn_price::plain_fallback_notice(&book, usage, &mut answered_key)
                    {
                        let _ = writeln!(out2.borrow_mut(), "{n}");
                    }
                    let line = super::turn_price::plain_footer(&pricing, &book, usage);
                    let _ = writeln!(out2.borrow_mut(), "{line}");
                }
                out2.borrow_mut().flush()?;
                context = tid;
            }
            Err(cause) => {
                // End a cut-off reply's line so the next one starts clean.
                if streamed.get() {
                    writeln!(out2.borrow_mut())?;
                    out2.borrow_mut().flush()?;
                }
                let cause = mur_common::channel::failure_with_advice(&cause);
                eprintln!("error: {}", super::scrub::scrub_str(&cause));
                unanswered += 1;
            }
        }
    }
    if unanswered > 0 && !interactive {
        anyhow::bail!("{unanswered} of {messages} messages got no reply from '{agent}'");
    }
    Ok(())
}

/// What to say when an answer did not reach the agent.
fn undelivered_note(tool: &str, err: &str) -> String {
    match super::recover::classify_hitl_failure(err) {
        // Another window was faster; what it said stands.
        super::recover::HitlFailure::Answered(first) => super::hitl_elsewhere::note(tool, first),
        _ => format!("failed to deliver decision for `{tool}`: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_plain_prompt_shows_the_whole_call() {
        let command = format!(
            "echo {}; rm -rf ./x; echo {}",
            "a".repeat(400),
            "b".repeat(400)
        );
        let text = stream::call_text(&json!({
            "tool_name": "bash",
            "tool_input": { "command": command, "cwd": "/srv" },
        }));
        assert!(text.contains(&command), "{text}");
        assert!(text.contains("tool_input.cwd: /srv"), "{text}");
    }

    /// Only the first of several calls used to be asked about; the rest hung
    /// until the runtime's timeout denied them.
    #[test]
    fn every_call_of_a_batch_is_answered_on_its_own_id() {
        let ids = |v: &serde_json::Value| -> Vec<String> {
            stream::gated_calls(v)
                .iter()
                .map(|c| c["hitl_id"].as_str().unwrap().to_string())
                .collect()
        };
        let batch = json!({
            "hitl_id": "h1",
            "tool_name": "bash",
            "calls": [{ "hitl_id": "h1" }, { "hitl_id": "h2" }, { "hitl_id": "h3" }],
        });
        assert_eq!(ids(&batch), ["h1", "h2", "h3"]);
        // A runtime that predates `calls`, and one that sends it empty.
        assert_eq!(ids(&json!({ "hitl_id": "h1" })), ["h1"]);
        assert_eq!(ids(&json!({ "hitl_id": "h1", "calls": [] })), ["h1"]);
    }

    #[test]
    fn a_stale_runtime_is_reported_with_its_fix() {
        let err = "agent 'qa' is running a stale runtime (proto 9, build x); \
                   Run 'mur agent restart qa' to apply the installed runtime.";
        let note = undelivered_note("bash", err);
        assert!(note.contains("failed to deliver"), "{note}");
        assert!(note.contains("mur agent restart qa"), "{note}");
    }

    #[test]
    fn an_answer_given_elsewhere_is_not_called_a_failure() {
        let err = r#"agent 'qa' returned error: {"code":-32014,"message":"approval already answered: approved"}"#;
        let note = undelivered_note("bash", err);
        assert!(note.contains("approved in another session"), "{note}");
        assert!(!note.contains("failed"), "{note}");
    }
}
