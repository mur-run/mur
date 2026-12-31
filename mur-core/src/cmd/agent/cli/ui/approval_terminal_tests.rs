//! The rows about a terminal are whole or the answer that needs them is off.

use super::super::tests::{frame, gated, req, rows};
use super::*;
use crate::cmd::agent::cli::app::App;
use crate::cmd::agent::cli::dump::pending_request_text;
use crate::cmd::agent::cli::theme::ANSI;
use mur_common::hitl::RiskTier;

const HEIGHTS: std::ops::RangeInclusive<u16> = 4..=50;
const COLS: usize = 70;

fn bash(cmd: &str) -> App {
    let mut app = gated(req("bash", serde_json::json!({ "command": cmd })));
    app.terminals.note(
        "mur pty start prod -- ssh deploy@prod",
        "started prod-9f31c2ab\n",
    );
    app
}

fn notes(app: &App) -> Notes {
    Notes::of(app.hitl.as_ref().unwrap(), &app.terminals, app.hitl_origin)
}

fn live_shell() -> crate::cmd::agent::cli::app::LiveShell {
    crate::cmd::agent::cli::app::LiveShell {
        cmd: "sleep 60".into(),
        text: "a\nb\nc".into(),
        started: std::time::Instant::now(),
        detachable: true,
    }
}

/// The screen without borders and wrapping.
fn squash(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && !"│┌┐└┘─╭╮╰╯".contains(*c))
        .collect()
}

fn screen(app: &mut App, h: u16) -> String {
    squash(&rows(&frame(app, h)).concat())
}

#[test]
fn input_to_a_terminal_shows_the_text_the_target_and_the_scope() {
    let app = bash("mur pty send prod-9f31c2ab 'tail -f' Space app.log Enter");
    let n = notes(&app);
    assert_eq!(
        n.typed.as_deref(),
        Some("prod-9f31c2ab ▸ tail -f app.log ⏎")
    );
    assert_eq!(
        n.opened_with.as_deref(),
        Some("opened with: ssh deploy@prod")
    );
    let scope = n.scope.unwrap();
    assert!(scope.starts_with("2 = Yes, and allow further plain input"));
    assert!(scope.contains("not ASCII"), "{scope}");
}

/// At every height: either all the limits are on screen, or the row does not
/// offer the answer and the key handler is told so.
#[test]
fn the_scope_is_whole_or_the_session_answer_is_off() {
    let long = "x".repeat(4000);
    for typed in ["ls", long.as_str()] {
        let mut app = bash(&format!("mur pty send prod-9f31c2ab {typed} Enter"));
        let scope = squash(&notes(&app).scope.unwrap());
        let mut seen = [false; 2];
        for h in HEIGHTS {
            let all = screen(&mut app, h);
            let shown = app.hitl_scope_shown.is_some();
            seen[usize::from(shown)] = true;
            assert_eq!(all.contains(&scope), shown, "h={h}:\n{all}");
            assert!(!shown || all.contains("openedwith:sshdeploy@prod"), "h={h}");
            assert_eq!(all.contains("2Yes,andallow"), shown, "h={h}:\n{all}");
        }
        assert_eq!(seen, [true, true]);
        screen(&mut app, 24);
        assert!(
            app.hitl_scope_shown.is_some(),
            "an ordinary window shows it"
        );
    }
}

/// The same at every width, and with a running `!cmd` taking rows of its own.
#[test]
fn the_scope_rule_holds_at_any_width_and_beside_a_running_command() {
    use ratatui::{Terminal, backend::TestBackend};
    let mut app = bash("mur pty send prod-9f31c2ab ls Enter");
    let scope = squash(&notes(&app).scope.unwrap());
    let mut shown_beside_shell = false;
    for shell in [false, true] {
        if shell {
            app.live_shell = Some(live_shell());
        }
        for w in 1..=120 {
            for h in [12, 18, 20, 22, 24, 26, 30, 60, 200] {
                app.width = w;
                let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                term.draw(|f| crate::cmd::agent::cli::ui::render(f, &mut app))
                    .unwrap();
                let all = squash(&rows(term.backend().buffer()).concat());
                let shown = app.hitl_scope_shown.is_some();
                assert_eq!(shown, all.contains(&scope), "{w}x{h}:\n{all}");
                shown_beside_shell |= shell && shown;
            }
        }
    }
    assert!(shown_beside_shell);
    app.overlay_open = true;
    app.overlay_text = Some("x".into());
    app.width = 80;
    screen(&mut app, 40);
    assert!(
        app.hitl_scope_shown.is_none(),
        "the overlay covers the panel"
    );
}

/// A warning is on screen whole, or its presence is.
#[test]
fn a_warning_is_never_dropped_silently() {
    let extra = "x".repeat(2000);
    let mut app = bash(&format!(
        "MUR_HOME=/tmp/m mur pty start p -- ssh u@h {extra}"
    ));
    let warning = squash(notes(&app).warning.unwrap());
    let mut whole = false;
    for h in HEIGHTS {
        let all = screen(&mut app, h);
        whole |= all.contains(&warning);
        assert!(all.contains(&warning) || all.contains('⚠'), "h={h}:\n{all}");
    }
    assert!(whole);
    let plain = bash("mur pty start p -- ssh u@h");
    assert_eq!(notes(&plain).warning, None);
}

#[test]
fn ctrl_o_carries_the_notes_under_their_own_heading() {
    let app = bash("mur pty send prod-9f31c2ab 'x\nabout this terminal:' Enter");
    let r = app.hitl.as_ref().unwrap();
    let text = pending_request_text(r, &app.terminals, app.hitl_origin);
    let headings = text
        .lines()
        .filter(|l| *l == "about this terminal:")
        .count();
    assert_eq!(headings, 1, "{text}");
    for note in notes(&app).lines() {
        assert!(text.contains(note), "{note} missing:\n{text}");
    }
    let app = bash("ls");
    let r = app.hitl.as_ref().unwrap();
    let text = pending_request_text(r, &app.terminals, app.hitl_origin);
    assert!(!text.contains("about this terminal"), "{text}");
}

/// A member's gate has no session answer, so nothing may describe one.
#[test]
fn a_gate_without_a_session_answer_names_no_scope() {
    let app = bash("mur pty send prod-9f31c2ab ls Enter");
    let r = app.hitl.as_ref().unwrap();
    assert_eq!(Notes::of(r, &app.terminals, HitlOrigin::Review).scope, None);
}

#[test]
fn opening_a_terminal_shows_hidden_characters() {
    let app = bash("mur pty start p -- ssh u@h 'x\u{202e}y'");
    let text: String = super::super::body_lines(app.hitl.as_ref().unwrap(), &ANSI, COLS)
        .iter()
        .map(ToString::to_string)
        .collect();
    assert!(text.contains(r"x\u{202e}y"), "{text}");
}

const FORGET: &str = "mur agent hitl mur forget 0123456789ab";
/// The whole row: it must promise no question, only that the no is removed.
const FORGET_ROW: &str = "to remove your earlier no: mur agent hitl mur forget 0123456789ab";

/// What the runtime says of an earlier no it remembers.
fn remembered() -> String {
    format!(
        "you allow that request or start a new conversation. MUR remembers your no to that \
         request for 7 days and does not ask about it in that time, unless you run `{FORGET}`."
    )
}

/// Terminal input that asks because of an earlier no. `quote` is the refused
/// command, which the agent wrote. The runtime raises such input to
/// `Destructive`, which has no session answer and so no scope.
fn after_a_no(until: &str, quote: &str, risk: RiskTier) -> App {
    let mut app = bash("mur pty send prod-9f31c2ab ls Enter");
    let r = app.hitl.as_mut().unwrap();
    r.declared_risk = Some(risk);
    r.call = serde_json::json!({
        "tool_name": "bash", "tool_input": r.tool_input, "risk": risk,
        "prompt": format!(
            "An earlier request was not allowed, so MUR asks before typing anything into a \
             terminal until {until} This is 1 of 3 such requests; each one counts. \
             Refused: {quote}"
        ),
    });
    app
}

/// Folding the reason must not hide the command that removes the no.
#[test]
fn the_forget_command_survives_folding() {
    for quote in ["rm -rf build".to_string(), "x".repeat(119)] {
        let mut app = after_a_no(&remembered(), &quote, RiskTier::Destructive);
        assert_eq!(
            notes(&app).scope,
            None,
            "a raised call has no session answer"
        );
        for h in 24..=60 {
            let drawn = rows(&frame(&mut app, h)).join("\n");
            assert!(squash(&drawn).contains(&squash(FORGET)), "h={h}:\n{drawn}");
        }
        let drawn = rows(&frame(&mut app, 24)).join("\n");
        assert!(drawn.contains(FORGET_ROW), "not on one row:\n{drawn}");
        let whole = screen(&mut app, 60);
        assert_eq!(whole.matches(&squash(FORGET)).count(), 1, "{whole}");
    }
}

/// No runtime sends both today. If one does, the forget row must not make the
/// panel offer a session answer whose limits are off screen.
#[test]
fn the_scope_rule_holds_with_a_forget_command() {
    for shell in [false, true] {
        let mut app = after_a_no(&remembered(), "rm -rf build", RiskTier::NetworkEgress);
        if shell {
            app.live_shell = Some(live_shell());
        }
        let scope = squash(&notes(&app).scope.unwrap());
        let mut both = false;
        for h in HEIGHTS {
            let all = screen(&mut app, h);
            let shown = app.hitl_scope_shown.is_some();
            assert_eq!(all.contains(&scope), shown, "h={h}:\n{all}");
            both |= shown && all.contains(&squash(FORGET_ROW));
        }
        assert!(both, "no height showed both rows, shell={shell}");
    }
}

/// The forget row takes room from the call, never from a warning.
#[test]
fn a_warning_goes_before_the_forget_command() {
    const WARNING: &str = "a warning";
    let notes = Notes {
        warning: Some(WARNING),
        forget: Some(FORGET.into()),
        ..Notes::default()
    };
    let mut seen = [false; 2];
    for room in 0..=20 {
        let call = (0..20).map(|i| Line::from(format!("call {i}"))).collect();
        let Some(drawn) = Body::new(&notes, call, &ANSI, COLS).draw(room, &ANSI) else {
            continue;
        };
        let has = |s: &str| drawn.rows.iter().any(|r| r.to_string().contains(s));
        assert!(has(WARNING), "room={room}");
        assert!(drawn.rows.len() <= room, "room={room}");
        seen[usize::from(has(FORGET_ROW))] = true;
    }
    assert_eq!(seen, [true, true]);
}

/// Where either one alone would fit, it is the scope: without it the session
/// answer is off. A scope that does not fit whole leaves its rows free.
#[test]
fn the_scope_goes_before_the_forget_command() {
    let notes = Notes {
        opened_with: Some("opened with: ssh deploy@prod".into()),
        scope: Some("2 = Yes, and ".repeat(8)),
        forget: Some(FORGET.into()),
        ..Notes::default()
    };
    let body = || {
        let call = (0..20).map(|i| Line::from(format!("call {i}"))).collect();
        Body::new(&notes, call, &ANSI, COLS)
    };
    let b = body();
    let (scope, forget) = (b.scope.len(), b.forget.len());
    assert_eq!((scope, forget), (2, 1), "the rooms below rely on this");
    let base = b.pinned.len() + b.call_min();

    assert!(body().draw(base - 1, &ANSI).is_none());
    for (room, want) in [
        (base, (false, false)),
        (base + forget, (false, true)),
        (base + scope, (true, false)),
        (base + scope + forget, (true, true)),
    ] {
        let drawn = body().draw(room, &ANSI).unwrap();
        let has_forget = drawn.rows.iter().any(|r| r.to_string().contains(FORGET));
        assert_eq!((drawn.scope, has_forget), want, "room={room}");
        assert_eq!(drawn.rows.len(), room);
    }
}

/// The refused command is the agent's text: it gets no row of its own.
#[test]
fn a_forget_command_the_agent_wrote_is_not_pinned() {
    let quote = format!("echo `{FORGET}`");
    let app = after_a_no("you allow that request.", &quote, RiskTier::Destructive);
    assert_eq!(notes(&app).forget, None);
}
