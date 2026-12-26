//! Key and mouse dispatch, moved out of `events.rs` for CLAUDE.md §5's
//! 800-line rule. Pure movement: verbatim.

use super::*;

/// One terminal event. Afterwards an empty composer clears the reviewer's
/// agent-text mark: only text entered after that is the user's (spec §5.1).
pub(super) async fn handle_event(app: &mut App, ev: Event, tx: &mpsc::Sender<StreamMsg>) {
    dispatch_event(app, ev, tx).await;
    if app.input_text().is_empty() {
        app.reviewer.composer_emptied();
    }
}

async fn dispatch_event(app: &mut App, ev: Event, tx: &mpsc::Sender<StreamMsg>) {
    match ev {
        Event::Key(key) if key.kind == KeyEventKind::Press || key.kind == KeyEventKind::Repeat => {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            // §3.4 / AC-P3b-4a: closing with the worker still finishing its turn
            // closes the input. Only Esc and the Ctrl combos (the second Ctrl+D)
            // are read; nothing else may reach the composer.
            if app.review.as_ref().is_some_and(|r| r.closing) && !ctrl && key.code != KeyCode::Esc {
                return;
            }
            // The transcript overlay (Ctrl+O) is a full-screen view drawn over
            // everything else, including the HITL modal. It stays in raw mode
            // and routes every key through the pure `overlay_key_action`
            // dispatch instead of dropping to a blocking stdin read, so
            // Ctrl+D/Esc are never swallowed and no key ever leaks into the
            // composer once it closes.
            if app.overlay_open {
                match overlay_key_action(key.code, key.modifiers) {
                    OverlayKeyAction::Close => {
                        app.overlay_open = false;
                        app.overlay_text = None;
                        app.overlay_title = None;
                        leave_fullscreen(app);
                    }
                    OverlayKeyAction::CloseAndQuit => {
                        app.overlay_open = false;
                        app.overlay_text = None;
                        app.overlay_title = None;
                        leave_fullscreen(app);
                        request_quit(app, tx);
                    }
                    OverlayKeyAction::Scroll(step) => {
                        app.overlay_scroll =
                            apply_overlay_scroll(app.overlay_scroll, step, app.overlay_page);
                    }
                    OverlayKeyAction::Ignore => {}
                }
                return;
            }
            if super::hitl_elsewhere::swallows(app, &key) {
                return;
            }
            if app.hitl.is_some() {
                handle_hitl_key(app, key, ctrl, tx);
                return;
            }
            if super::cards::on_key(app, key, ctrl, tx) {
                return;
            }
            // Stale-decision swallow: a gate that auto-resolves (read lane,
            // /auto, session allow) the moment the operator presses a decision
            // key would otherwise send that keystroke into the composer as
            // text. For a short window after any resolution, eat one more
            // decision key so the composer stays clean.
            if let Some(t) = app.hitl_resolved_at
                && t.elapsed() < std::time::Duration::from_millis(800)
                && matches!(
                    key.code,
                    KeyCode::Char('y' | 'Y' | 'a' | 'A' | 'n' | 'N') | KeyCode::Esc
                )
            {
                return;
            }
            if key.code != KeyCode::Esc {
                app.last_esc_at = None;
                app.esc_hint = false;
            }
            // Any keypress other than a repeat Ctrl+C disarms the quit
            // confirmation, mirroring the Esc arm/hint reset above.
            let is_ctrl_c = ctrl && matches!(key.code, KeyCode::Char('c'));
            if !is_ctrl_c {
                app.last_ctrl_c_at = None;
                app.ctrl_c_hint = false;
            }
            // Same for the "quit kills N jobs" arm: only a repeat quit key
            // (Ctrl+D, or Ctrl+C's double-press path) keeps it.
            if !(ctrl && matches!(key.code, KeyCode::Char('c' | 'd'))) {
                app.jobs_quit_armed_at = None;
            }
            let shift = key.modifiers.contains(KeyModifiers::SHIFT);
            // Alt/Option+Enter is a universal newline fallback: legacy
            // terminals report Alt via a plain ESC prefix with no protocol
            // opt-in, unlike Shift which needs the (not-universally-supported)
            // keyboard-enhancement protocol pushed in `TerminalGuard::enter`.
            let alt = key.modifiers.contains(KeyModifiers::ALT);
            // While the completion menu is open it owns navigation / accept /
            // dismiss keys; everything else falls through to normal editing and
            // re-filters the menu at the end of this handler.
            // Tab reaches an insert-only chip even over the reply chooser.
            if proposal::owns_tab_over_chooser(app, &key) && proposal::handle_key(app, &key) {
                return;
            }
            if app.completion.is_some() {
                match key.code {
                    // Chooser (suggested replies): a digit picks that option and
                    // sends it straight away — the fast path fzf/gum/Claude Code
                    // all offer. Only in `spaced` mode and only for an in-range
                    // index, so digit-typing still works in the slash menu.
                    KeyCode::Char(d @ '1'..='9')
                        if !ctrl
                            && !alt
                            && app.completion.as_ref().is_some_and(|c| {
                                c.spaced && (d as usize - '1' as usize) < c.items.len()
                            }) =>
                    {
                        let idx = d as usize - '1' as usize;
                        if let Some(c) = app.completion.as_mut() {
                            c.selected = idx;
                        }
                        let sends = app
                            .completion
                            .as_ref()
                            .and_then(|c| c.items.get(idx))
                            .is_some_and(|cand| !cand.has_children);
                        completion_accept(app);
                        if sends {
                            submit(app, tx).await;
                        }
                        return;
                    }
                    // Ctrl+↑/↓ resizes the chooser band (agent chooser only).
                    KeyCode::Up if ctrl && app.completion.as_ref().is_some_and(|c| c.spaced) => {
                        app.chooser_grow = app.chooser_grow.saturating_add(1);
                        return;
                    }
                    KeyCode::Down if ctrl && app.completion.as_ref().is_some_and(|c| c.spaced) => {
                        app.chooser_grow = app.chooser_grow.saturating_sub(1);
                        return;
                    }
                    KeyCode::Up => {
                        completion_move(app, -1);
                        return;
                    }
                    KeyCode::Down => {
                        completion_move(app, 1);
                        return;
                    }
                    KeyCode::Char('p') if ctrl => {
                        completion_move(app, -1);
                        return;
                    }
                    KeyCode::Char('n') if ctrl => {
                        completion_move(app, 1);
                        return;
                    }
                    KeyCode::Tab => {
                        completion_accept(app);
                        return;
                    }
                    // A reply chooser offers replies for an empty composer;
                    // once there is a draft, Enter sends the draft (#2125).
                    KeyCode::Enter
                        if app.completion.as_ref().is_some_and(|c| c.spaced)
                            && !app.input_text().is_empty() =>
                    {
                        app.completion = None;
                    }
                    KeyCode::Enter => {
                        // Enter accepts the candidate; if it is a leaf (no
                        // submenu) we also send right away instead of forcing a
                        // second Enter.
                        let sends = app
                            .completion
                            .as_ref()
                            .and_then(|c| c.items.get(c.selected))
                            .is_some_and(|cand| !cand.has_children);
                        completion_accept(app);
                        if sends {
                            submit(app, tx).await;
                        }
                        return;
                    }
                    KeyCode::Esc => {
                        app.completion = None;
                        return;
                    }
                    _ => {}
                }
            }
            // Proposal chip (the ghost is one too): after HITL and the
            // completion overlay (spec §2 priority).
            if proposal::handle_key(app, &key) {
                return;
            }
            match key.code {
                KeyCode::Char('d') if ctrl => request_quit(app, tx),
                KeyCode::Char('c') if ctrl => handle_ctrl_c(app, tx),
                // Ctrl+B backgrounds a running `!cmd`, else a running agent
                // turn (#2712); with neither it keeps its emacs meaning
                // (cursor back) via the fallthrough.
                KeyCode::Char('b')
                    if ctrl
                        && (app.live_shell.as_ref().is_some_and(|l| l.detachable)
                            || bg_turn::can_background(app)) =>
                {
                    bg_turn::background_foreground(app, tx);
                }
                KeyCode::Char('u') if ctrl => app.clear_input(),
                KeyCode::Char('v') if ctrl => {
                    if !attach_clipboard_image(app) {
                        app.push_system(
                            "no image in clipboard — copy a screenshot then Ctrl+V (or Cmd+V / drag an image file)",
                        );
                    }
                }
                KeyCode::Char('o') if ctrl => {
                    scrollback_dump(app);
                }
                // Ctrl+T (moniTor) works on every terminal; Alt+Monitor is the
                // better mnemonic but on macOS types a literal 'µ' unless
                // Option-as-Meta is enabled, so both are bound to the same
                // handler — whichever the terminal actually delivers. Never
                // Ctrl+M: `^M` IS Enter (carriage return) on every terminal,
                // so binding it would submit the half-typed message instead
                // of opening the monitor list.
                KeyCode::Char('t') if ctrl => {
                    monitor::handle(app, &[], tx).await;
                }
                KeyCode::Char('m' | 'M') if alt => {
                    monitor::handle(app, &[], tx).await;
                }
                // Ctrl+R — re-run the request whose approval expired (#8):
                // refill the composer from the stashed `expired_retry` so the
                // user can resend with one key. Only when something is stashed
                // and the composer is empty, so it never clobbers a draft.
                KeyCode::Char('r') if ctrl => {
                    if app.input_text().is_empty()
                        && let Some(text) = app.expired_retry.take()
                    {
                        app.set_input(&text);
                        app.reviewer.note_recalled(&text);
                    }
                }
                KeyCode::PageUp => {
                    app.scroll_back = app.scroll_back.saturating_add(app.scroll_page.max(1))
                }
                KeyCode::PageDown => {
                    app.scroll_back = app.scroll_back.saturating_sub(app.scroll_page.max(1))
                }
                KeyCode::Tab => refresh_completion_with(app, true),
                KeyCode::Enter if shift || alt => {
                    app.input.insert_newline();
                }
                KeyCode::Enter => submit(app, tx).await,
                // Shell-style input history: ↑ on the first composer line
                // recalls older sent messages; ↓ on the last line walks
                // newer / restores the stashed draft. Anywhere else the
                // arrows keep moving the cursor.
                KeyCode::Up if app.input.cursor().0 == 0 => {
                    if !app.history_prev() {
                        app.input.input(key);
                    }
                }
                KeyCode::Down if app.input.cursor().0 + 1 == app.input.lines().len() => {
                    if !app.history_next() {
                        app.input.input(key);
                    }
                }
                KeyCode::Esc => {
                    let action = esc_action(
                        app.last_esc_at,
                        app.streaming,
                        app.input_text().is_empty(),
                        app.review
                            .as_ref()
                            .map_or(ReviewEsc::Detached, review::esc_state),
                    );
                    match action {
                        EscAction::Arm => {
                            app.last_esc_at = Some(std::time::Instant::now());
                            app.esc_hint = true;
                        }
                        EscAction::ClearInput => {
                            app.clear_input();
                            app.last_esc_at = None;
                            app.esc_hint = false;
                        }
                        EscAction::CancelAndRestore => {
                            cancel_in_flight(app, tx);
                            // Only repopulate the composer from `last_sent`
                            // when it is empty. If the user typed a steer
                            // draft mid-turn and then double-ESC'd, that draft
                            // is what they want back — overwriting it with an
                            // older `last_sent` stranded stale text in the box
                            // that no later turn cleared (the "leftover
                            // steering line" bug).
                            // The bubble is withdrawn only when its text
                            // actually went back into the composer (#2442).
                            // A `!cmd` turn has no bubble: `last_sent` is an
                            // earlier turn's text, so nothing is restored.
                            let restore = app.turn_has_bubble() && app.input_text().is_empty();
                            if restore && let Some(text) = app.last_sent.clone() {
                                app.set_input(&text);
                                app.reviewer.note_recalled(&text);
                                if app.withdraw_cancelled_turn() {
                                    app.retract_cancelled_turn();
                                }
                            }
                            app.push_system(if restore {
                                "cancelled — message restored"
                            } else {
                                "cancelled"
                            });
                            app.last_esc_at = None;
                            app.esc_hint = false;
                        }
                        EscAction::RequestPause => {
                            review::keys::on_request_pause(app);
                            app.last_esc_at = Some(std::time::Instant::now());
                        }
                        EscAction::AbortTurn => {
                            review::keys::on_abort_turn(
                                app,
                                &review::keys::cancel_via_tokio(tx.clone()),
                            );
                            app.last_esc_at = None;
                        }
                        EscAction::DismissPrompt => {
                            review::dismiss_prompt(app);
                            app.last_esc_at = None;
                            app.esc_hint = false;
                        }
                        EscAction::Nothing => {
                            app.last_esc_at = None;
                            app.esc_hint = false;
                        }
                    }
                }
                _ => {
                    app.input.input(key);
                }
            }
            refresh_completion(app);
            // Options deferred because the user had typed ahead (#2260)
            // surface the moment the composer is empty again.
            app.reveal_deferred_suggestions();
        }
        Event::Paste(text) => {
            // How Cmd+V image paste works: the terminal eats Cmd+V and pastes
            // the clipboard as bracketed text. For an image it pastes either the
            // temp-file PATH it wrote (iTerm2/most) or nothing/whitespace. So:
            //   image-file path  → load that file (covers Cmd+V & drag-drop)
            //   empty/whitespace → try the clipboard image (covers raw paste)
            //   otherwise        → ordinary text paste
            let trimmed = text.trim();
            if let Some(card) = app.ssh.card.as_mut() {
                // The composer is hidden behind an open card: a paste on any
                // other step must not land there unseen.
                if card.step == ssh_card::state::Step::Host {
                    card.paste(trimmed);
                }
                return;
            }
            if let Some((mime, b64)) = paste::image_from_paste(trimmed) {
                stage_image(app, mime, b64);
            } else if trimmed.is_empty() {
                // An empty bracketed paste is the terminal's signal for "the
                // clipboard has content but no text to give you" — try
                // reading an image off it directly. Previously a failed
                // read here fell through to `insert_str("")`, a silent
                // no-op with zero feedback; now it reports the same way
                // Ctrl+V does on the identical failure.
                if !attach_clipboard_image(app) {
                    app.push_system(
                        "paste looked like an image but the clipboard had none — copy a screenshot first",
                    );
                }
            } else {
                // #003: a newline in a paste may be one the pane PAINTED when
                // it wrapped this text on the way out, not one the user typed.
                // Rejoin those against the width we last rendered at; anything
                // ambiguous keeps its newline.
                app.input
                    .insert_str(paste::unwrap_soft_breaks(&text, app.wrap_width));
            }
            refresh_completion(app);
        }
        Event::Mouse(mouse_ev) => match mouse_ev.kind {
            MouseEventKind::ScrollUp => {
                app.scroll_back = app.scroll_back.saturating_add(MOUSE_SCROLL_STEP);
            }
            MouseEventKind::ScrollDown => {
                app.scroll_back = app.scroll_back.saturating_sub(MOUSE_SCROLL_STEP);
            }
            _ => {}
        },
        Event::FocusGained => {
            app.focused = true;
            app.session.read_shown();
        }
        Event::FocusLost => app.focused = false,
        _ => {}
    }
}
