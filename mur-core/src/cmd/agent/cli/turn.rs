//! Turn and shell-turn lifecycle, moved out of `mod.rs` for CLAUDE.md §4's
//! 800-line rule. Pure movement: verbatim.

use super::*;

pub(super) async fn submit(app: &mut App, tx: &mpsc::Sender<StreamMsg>) {
    app.clear_suggestion_ghost();
    // §5.2 / §7.1 / §8 step 4: the send gate, the ruling prompt or
    // `Paused — continue?` owns the next line, the empty one included (Enter
    // is an answer), so this precedes the empty-line return and slash parsing.
    if app.review.as_ref().is_some_and(|r| r.awaiting.is_some()) {
        let line = app.input_text();
        app.clear_input();
        review::answer(app, &line, tx);
        return;
    }
    let mut trimmed = app.input_text().trim().to_string();
    // Allow an image-only send (caption optional) when a screenshot is staged.
    if trimmed.is_empty() && app.pending_image.is_none() {
        return;
    }
    // Who wrote the line, read before skill expansion or @-mention routing
    // rewrites it (spec §5.1). Recorded under the typed text so ↑/↓ recall
    // of it carries the same origin.
    let origin = app.reviewer.send_origin();
    app.reviewer.note_send(&trimmed, origin);
    app.history_record(&trimmed);

    // A pending memory confirmation owns the next line: it is an answer, not a
    // message for the model, and not a slash command. Checked before slash
    // parsing so a typed `yes` cannot be read as anything else.
    if app.pending_memory_confirm.is_some() {
        app.clear_input();
        resolve_memory_confirm(app, &trimmed).await;
        app.menu_ctx =
            complete::MenuContext::load(&app.home, &app.agent, app.choice.model_ref.as_deref());
        return;
    }

    if let Some(cmd) = parse_slash(&trimmed) {
        // Skills are surfaced in the completion menu as slash commands
        // (`/brainstorming`) but are not built-ins, so parse_slash reports them
        // as Unknown. Route a matched skill to the agent as an invocation (the
        // runtime's trigger matcher picks it up) rather than erroring.
        if matches!(cmd, SlashCmd::Unknown(_))
            && let Some((skill, args)) = complete::matched_skill(&trimmed, &app.skills)
        {
            let extra = if args.is_empty() {
                String::new()
            } else {
                format!(" {args}")
            };
            trimmed = format!("Use the `{skill}` skill.{extra}");
            // fall through into the normal send path below
        } else {
            app.clear_input();
            handle_slash(app, cmd, tx).await;
            // One refresh site, not four. `/model`, `/secret`, `/remember` and
            // `/forget` each change one of these lists, and `handle_slash` has
            // early returns in most arms, so a per-arm refresh would rot the
            // first time an arm gains a return. Slash commands are typed by a
            // human; three small file reads per command is not a cost.
            app.menu_ctx =
                complete::MenuContext::load(&app.home, &app.agent, app.choice.model_ref.as_deref());
            return;
        }
    }
    // `!command` — run locally (like Claude Code's bang escape). Allowed while
    // a turn is generating: it never touches the agent connection.
    if let Some(cmd) = trimmed.strip_prefix('!').map(str::trim)
        && !cmd.is_empty()
    {
        app.clear_input();
        // #1779: `mur fleet review` is attended and fails on a null stdin.
        // Inside murmur the same thing is `/review`, so offer that line in
        // the composer instead of running a command that can only fail. This
        // comes before the busy check: it only fills the composer and never
        // touches the running job, so there is nothing to wait for.
        if let Some((sub, line)) = shell::review_redirect_named(cmd) {
            app.push_system(
                crate::cmd::fleet::review::constants::REVIEW_BANG_REDIRECT
                    .replace("{cmd}", sub)
                    .replace("{line}", &line),
            );
            app.set_input(&line);
            return;
        }
        // A trailing unquoted `&` makes it a job from the start: it never
        // takes the foreground slot, so the D7 busy check doesn't apply.
        let (cmd, background) = match shell::strip_background(cmd) {
            Some(c) => (c.trim_end(), true),
            None => (cmd, false),
        };
        if background {
            if shell::needs_terminal(cmd) {
                app.push_system(format!("`{cmd}` needs the terminal — run it without &"));
                return;
            }
            jobs_cmd::launch(app, cmd, true, tx).await;
            return;
        }
        // D7: one foreground job. Refuse before spawning — and never assign
        // over a live handle, which would drop its sender and silently
        // cancel the command already running.
        if app.shell.is_running() {
            let msg = match app.running_shell_command() {
                Some(running) => {
                    format!(
                        "a `!command` is already running (`{running}`) — Ctrl-C to stop it, Ctrl+B to background it"
                    )
                }
                None => {
                    "a `!command` is already running — Ctrl-C to stop it, Ctrl+B to background it"
                        .to_string()
                }
            };
            app.push_system(&msg);
            return;
        }
        // A command that waits on the user's own keystrokes cannot run on
        // the piped path: its stdin is null, so the first read is EOF and
        // `mur browser auth` dies with "stdin closed" before the person has
        // finished signing in. Hand it the real terminal instead, the way
        // `/login` does. Its output goes straight to the terminal, so there
        // is no card and nothing is forwarded to the agent.
        if shell::needs_terminal(cmd) {
            app.pending_handover = Some(super::app::HandoverRequest {
                pre: vec![],
                argv: shell::handover_argv(cmd),
                label: format!("!{cmd}"),
                done_note: Some(format!("!{cmd}: finished ✓")),
                _lock: None,
            });
            super::term::note_handover_deferred(app, &format!("!{cmd}"));
            return;
        }
        jobs_cmd::launch(app, cmd, false, tx).await;
        return;
    }
    // at-mention C3 (S2): `@<pane agent>[#N] text`. Before the streaming
    // branch, so a `#N` switch is refused rather than steered. A refused
    // mention leaves the composer as typed, to fix the target.
    let epoch = app.session_epoch;
    let Some(text) = mention_submit::route(app, &trimmed) else {
        return;
    };
    if text.is_empty() && app.pending_image.is_none() {
        // A bare `@a#N`: the switch was the whole request.
        app.clear_input();
        // Unless that conversation was already in front.
        if app.session_epoch != epoch {
            super::open_notice::check_opened(app, tx);
        }
        return;
    }
    trimmed = text;
    // While a turn is generating: steer it if we have a live task id,
    // otherwise fall back to the old reject message.
    if app.streaming {
        // `turn/steer` carries a string, so an image cannot ride a steer: the
        // text would go, the image would stay staged, and the agent would
        // truthfully answer "no image" — or, for an image-only send, the
        // runtime would reject the empty steer. Hold the whole message
        // instead. ponytail: queueing it for the next turn needs a hook at
        // every turn-end site in app.rs; do that if "press Enter again" grates.
        if app.pending_image.is_some() {
            app.push_system(
                "📎 an image can't steer a running turn — wait for it to finish (or Ctrl+C), then press Enter again",
            );
            return;
        }
        if let Some(task_id) = app.current_task_id.clone() {
            app.clear_input();
            // Finished jobs' output rides the steer; the label stays the typed text.
            let msg = with_queued_jobs(app, trimmed.clone());
            steer_now(app, task_id, msg, &trimmed, tx);
        } else {
            app.push_system("still generating — press Ctrl+C to cancel first");
        }
        return;
    }
    // Required-memory budget gate (plan §9). If the permanent instructions do
    // not fit their fixed reservation, the turn is BLOCKED: either every
    // Required memory is injected or none is, so there is no honest way to
    // send this message. The composer is deliberately left untouched — the
    // model was never called, and the user presses Enter again after making
    // room. No automatic retry, and no escape hatch in P1.
    //
    // Checked before `over_budget()` so the two refusals cannot both fire.
    if let Some(overlay) = memory_cmds::required_budget_block(&app.home, &app.agent) {
        app.push_system(overlay);
        return;
    }

    // Session budget cap: refuse a NEW turn once estimated spend hits the cap.
    // (An in-flight turn is handled by the streaming branch above; this only
    // gates starting a fresh one.) Fails open when the model has no pricing, so
    // it never blocks turns whose cost we can't estimate. Input is left intact
    // so the user can copy what they composed.
    if app.over_budget() {
        let cap = app.budget_usd.unwrap_or(0.0);
        let spent = app.session_cost().unwrap_or(0.0);
        app.push_system(format!(
            "↯ session budget reached — spent ~${spent:.2} of ${cap:.2}. Restart `mur agent cli` to reset."
        ));
        return;
    }

    app.last_sent = Some(trimmed.clone());
    // A fresh send supersedes any expired-approval retry offer (#8).
    app.expired_retry = None;
    app.clear_input();
    code_nav_tip::maybe_offer(app);
    let trimmed = with_queued_jobs(app, trimmed);
    start_turn(app, trimmed, origin, tx);
}

/// Prepend the finished jobs' blocks that belong to this conversation to a
/// message the user is sending. Called only once the send is certain, so a
/// refused send leaves them queued.
fn with_queued_jobs(app: &mut App, text: String) -> String {
    let cur = app.channel.as_ref().map(|c| c.id.clone());
    let rides = app.jobs.take_queued(app.session_epoch, cur.as_deref());
    if rides.is_empty() {
        text
    } else {
        format!("{}\n\n{text}", rides.join("\n\n"))
    }
}

/// Start a fresh `message/send` turn: record + persist the user text, build
/// the params, and spawn the streaming worker. The params are kept on `app`
/// so a dial that dies before the runtime starts the turn can be replayed
/// once — by then the user's message is already persisted to the channel and
/// must not be dropped silently (#714).
///
/// `origin` says who wrote `trimmed` (spec §5.1): only `Keystroke` turns can
/// ever reach the HITL reviewer. A new caller passes `Generated` unless the
/// text is, byte for byte, something the user typed.
pub(super) fn start_turn(
    app: &mut App,
    trimmed: String,
    origin: TurnOrigin,
    tx: &mpsc::Sender<StreamMsg>,
) {
    // The user event could not be written: `begin_user_turn` already said so
    // and withdrew the bubble; nothing is dialed (at-mention C1).
    let Some(task_id) = app.begin_user_turn(&trimmed) else {
        return;
    };
    app.reviewer.note_turn(&task_id, &trimmed, origin);
    // Under the text as sent, too: Esc-Esc and Ctrl+R put back `last_sent`,
    // the rewritten form.
    app.reviewer.note_send(&trimmed, origin);
    // The working directory is NOT prose here — it rides as `context.cwd`
    // in `build_params`, every turn.
    let mut params = build_params(
        &trimmed,
        &task_id,
        app.context_task_id.as_deref(),
        app.pending_image
            .as_ref()
            .map(|(m, b)| (m.as_str(), b.as_str())),
        app.cwd.as_deref(),
        app.pending_channel
            .as_ref()
            .map(|(id, seq)| (id.as_str(), *seq)),
    );
    app.pending_image = None;
    let sync = app.choice.prepare(&app.home, &app.agent, &mut params);
    app.inflight_params = Some(params.clone());
    spawn_stream(
        app.home.clone(),
        app.agent.clone(),
        params,
        task_id,
        tx.clone(),
        sync,
    );
}

/// End the running `!cmd` from any exit — Ctrl-C, quit, `/clear`, a channel
/// switch — and close its card on the spot (D8, D11).
///
/// `hard` is quit: signal the group synchronously, because nothing will be
/// left to run a grace timer. Nothing is routed to the agent either way: the
/// user stopped this on purpose (D4).
pub(super) fn stop_shell(app: &mut App, hard: bool) {
    // Read first: `cancel` can empty the slot, `finish_shell` the live card.
    let stopped = app
        .shell
        .slot_gen()
        .zip(app.running_shell_command().map(str::to_string));
    if !shell::cancel(&mut app.shell, hard) {
        return; // nothing was running
    }
    // Stamp `[cancelled]`, clear `streaming` (which also stops the footer
    // rendering as live), and persist. The late `ShellDone` will be dropped
    // by the generation check, so this is the only chance to do it.
    let _ = app.finish_shell(&shell::ShellEnd::Cancelled);
    // `None` for a command already stopped once: keep what that stop noted.
    // Taken after the card, whose write can give the conversation its channel.
    if let Some((gen_id, cmd)) = stopped {
        let origin = jobs_cmd::origin_now(app);
        app.stopped_shells
            .insert(gen_id, super::app::StoppedShell { cmd, origin });
    }
}

/// Route a finished `!cmd`'s output: start a turn, steer the live one, or
/// say why it went nowhere. The card is already finalised by the caller.
pub(super) fn finish_shell_turn(
    app: &mut App,
    cmd: &str,
    end: &shell::ShellEnd,
    output: String,
    tx: &mpsc::Sender<StreamMsg>,
) {
    let block = shell_block(cmd, &shell::cap_tail(&output, shell::SHELL_MAX_BYTES));
    match route_shell_output(
        !end.reaches_agent(),
        app.streaming,
        app.current_task_id.as_deref(),
        app.over_budget(),
    ) {
        ShellRoute::Start => start_shell_turn(app, block, tx),
        ShellRoute::Steer(task_id) => {
            let label = format!("$ {cmd} output");
            steer_now(app, task_id, block, &label, tx);
        }
        ShellRoute::Skip(why) => app.push_system(why),
    }
}

/// Start a turn whose transcript entry is the Shell card already opened by
/// `begin_shell` and closed by `finish_shell`: no User bubble, no second
/// channel event. A staged image is left staged — it belongs to the user's
/// next typed message.
pub(super) fn start_shell_turn(app: &mut App, block: String, tx: &mpsc::Sender<StreamMsg>) {
    let task_id = app.begin_turn();
    // S1: the turn answers the shell Note `finish_shell` just wrote.
    let mut params = build_params(
        &block,
        &task_id,
        app.context_task_id.as_deref(),
        None,
        app.cwd.as_deref(),
        app.pending_channel
            .as_ref()
            .map(|(id, seq)| (id.as_str(), *seq)),
    );
    let sync = app.choice.prepare(&app.home, &app.agent, &mut params);
    app.inflight_params = Some(params.clone());
    spawn_stream(
        app.home.clone(),
        app.agent.clone(),
        params,
        task_id,
        tx.clone(),
        sync,
    );
}

/// Inject `msg` into the live turn `task_id`. `label` is what the transcript
/// shows after "↗ steering:" — the typed text for a message, a short tag for
/// a shell block that would otherwise fill the screen twice.
pub(super) fn steer_now(
    app: &mut App,
    task_id: String,
    msg: String,
    label: &str,
    tx: &mpsc::Sender<StreamMsg>,
) {
    // Before the send, so a review that ends meanwhile already sees it.
    app.reviewer.note_steer(&task_id);
    let (h, a) = (app.home.clone(), app.agent.clone());
    let t = tx.clone();
    app.push_system(format!("↗ steering: {label}"));
    tokio::spawn(async move {
        if let Err(e) = stream::steer_turn(h, a, task_id.clone(), msg.clone()).await {
            let err = format!("{e:#}");
            let out = match recover::classify_steer_failure(&err) {
                // The runtime restarted (tasks live in memory only):
                // the steered task is gone. Drop the dead binding and
                // replay the text as a fresh turn on the same channel so
                // it is not lost (#713).
                recover::SteerFailure::TaskGone => StreamMsg::TurnLost {
                    task_id,
                    note: "agent restarted — continuing in this conversation".to_string(),
                    resend: Some(msg),
                },
                recover::SteerFailure::Other => StreamMsg::Note(format!("steer failed: {err}")),
            };
            let _ = t.send(out).await;
        }
    });
}
