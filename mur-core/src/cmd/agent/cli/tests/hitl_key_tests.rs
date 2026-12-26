//! `hitl_key_tests`, moved out of `cli/mod.rs` for CLAUDE.md §4's 800-line rule.
//! Pure movement: dedented one level, nothing else.

use super::super::*;

use crossterm::event::{KeyEvent, KeyEventState};

fn gate(app: &mut App) {
    app.hitl = Some(stream::HitlRequest {
        hitl_id: "h1".into(),
        step_id: None,
        tool_name: "write_file".into(),
        tool_input: serde_json::json!({}),
        deadline: std::time::Instant::now() + std::time::Duration::from_secs(300),
        declared_risk: None,
        reviewer_eligible: false,
        reviewer_ineligible: None,
        track_root: None,
        turn_cwd: None,
        call: serde_json::Value::Null,
    });
}

fn key(c: char) -> Event {
    Event::Key(KeyEvent {
        code: KeyCode::Char(c),
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    })
}

async fn type_str(app: &mut App, s: &str, tx: &mpsc::Sender<StreamMsg>) {
    for c in s.chars() {
        handle_event(app, key(c), tx).await;
    }
}

/// A non-character key (arrows, Enter, Esc) — the menu's live keys.
fn code(c: KeyCode) -> Event {
    Event::Key(KeyEvent {
        code: c,
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    })
}

fn ctrl(c: char) -> Event {
    Event::Key(KeyEvent {
        code: KeyCode::Char(c),
        modifiers: KeyModifiers::CONTROL,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    })
}

/// #939 §3: the composer guard above is right, but it made the composer a
/// trap — every decision key became text and `Ctrl+U`, the documented way
/// to empty the line, fell through to the textarea and deleted a single
/// character instead. With no live key that approves, the only remaining
/// exit was the 5-minute auto-deny.
#[tokio::test]
async fn ctrl_u_clears_the_composer_while_a_gate_is_open() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    gate(&mut app);

    type_str(&mut app, "why not", &tx).await;
    assert_eq!(app.input_text(), "why not");

    handle_event(&mut app, ctrl('u'), &tx).await;
    assert_eq!(
        app.input_text(),
        "",
        "Ctrl+U must clear the whole line, not delete one character"
    );
    assert!(app.hitl.is_some(), "clearing the composer must not decide");

    // ...and with the composer empty again the decision keys are live.
    handle_event(&mut app, key('y'), &tx).await;
    assert!(app.hitl.is_none(), "the gate is answerable again");
}

/// #940: after denying a call the transcript advised restarting the agent
/// "for the step view" of a tool that never executed. The hint's premise is
/// "a tool ran but streamed no step detail" — a deny satisfies the second
/// half for free, so the flag now moves at the decision, not at the request.
/// Opens the gate the way the runtime does — through `handle_stream`, which
/// is where the flag used to be set. Calling `gate()` directly would skip
/// the very line under test and pass either way.
fn gate_via_stream(app: &mut App, tx: &mpsc::Sender<StreamMsg>) {
    // An ask-first session: with the default auto-approve the request
    // would be answered on arrival and no gate would open to test.
    app.auto_approve = false;
    let task_id = "t1".to_string();
    app.current_task_id = Some(task_id.clone());
    let req = stream::HitlRequest {
        hitl_id: "h1".into(),
        step_id: None,
        tool_name: "bash".into(),
        tool_input: serde_json::json!({}),
        deadline: std::time::Instant::now() + std::time::Duration::from_secs(300),
        declared_risk: None,
        reviewer_eligible: false,
        reviewer_ineligible: None,
        track_root: None,
        turn_cwd: None,
        call: serde_json::Value::Null,
    };
    handle_stream(app, StreamMsg::Hitl { req, task_id }, tx);
    assert!(app.hitl.is_some(), "the gate opened");
}

/// An image staged while a turn is generating must not be split from its
/// caption: `turn/steer` is text-only, so the steer would go out without
/// the image and the composer would be cleared under it.
#[tokio::test]
async fn image_does_not_ride_a_steer_and_stays_staged() {
    let (tx, mut rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    app.begin_user_turn("working");
    app.pending_image = Some(("image/png".into(), "AAAA".into()));
    app.set_input("do you see it?");
    submit(&mut app, &tx).await;
    assert!(app.pending_image.is_some(), "image still staged");
    assert_eq!(app.input_text(), "do you see it?", "caption kept");
    assert!(
        !app.messages.iter().any(|m| m.text.contains("steering")),
        "no steer was announced"
    );
    assert!(app.messages.iter().any(|m| m.text.contains("image")));
    assert!(rx.try_recv().is_err(), "nothing was dialled");
}

#[tokio::test]
async fn denying_a_call_does_not_arm_the_old_runtime_hint() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    app.begin_user_turn("do it");
    gate_via_stream(&mut app, &tx);
    handle_event(&mut app, key('n'), &tx).await;
    assert!(app.hitl.is_none(), "the deny landed");
    assert!(
        !app.saw_hitl_this_turn,
        "a denied call never ran, so nothing is missing a step stream"
    );
    app.maybe_step_hint();
    assert!(
        !app.messages.iter().any(|m| m.text.contains("restart")),
        "no restart advice for a tool that did not execute"
    );
}

/// Control for the above: an *approved* call with no step events is exactly
/// the old-runtime case the hint exists for, and must still fire.
#[tokio::test]
async fn approving_a_call_still_arms_the_old_runtime_hint() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    app.begin_user_turn("do it");
    gate_via_stream(&mut app, &tx);
    handle_event(&mut app, key('y'), &tx).await;
    assert!(app.saw_hitl_this_turn, "an approved call executes");
    app.maybe_step_hint();
    assert!(
        app.messages.iter().any(|m| m.text.contains("restart")),
        "the old-runtime hint must survive the #940 fix"
    );
}

/// The bug this guards: typing a message while a gate was open let the
/// first `a` approve the call AND grant the tool for the whole session,
/// with the character deleted from the message ("modal" arrived "modl").
#[tokio::test]
async fn typing_a_message_never_decides_the_gate() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    // Ask-first session (`--ask`): the gate is the operator's to decide.
    app.auto_approve = false;
    gate(&mut app);

    type_str(&mut app, "add the test", &tx).await;

    assert!(app.hitl.is_some(), "gate must still be pending");
    assert!(app.session_tool_allow.is_empty(), "no session grant");
    assert!(!app.auto_approve, "no blanket auto-approve");
    assert_eq!(app.input_text(), "add the test", "text must be intact");
}

/// Once the composer holds text the operator is writing, not deciding —
/// even the single-press keys are ordinary characters.
#[tokio::test]
async fn decision_keys_are_text_once_the_composer_is_dirty() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    gate(&mut app);

    type_str(&mut app, "why", &tx).await; // 'y' must not approve
    type_str(&mut app, "not", &tx).await; // 'n' must not deny

    assert!(app.hitl.is_some(), "gate must still be pending");
    assert_eq!(app.input_text(), "whynot");
}

/// Deliberate path: arrow to the per-tool row, press Enter. One keystroke
/// can never hand out a session grant — the cursor starts on `Yes`.
#[tokio::test]
async fn menu_grants_the_session_allow_on_enter() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    gate(&mut app);
    app.hitl_selected = 0;

    handle_event(&mut app, code(KeyCode::Down), &tx).await;
    assert_eq!(app.hitl_selected, 1, "row 2 is the per-tool grant");
    assert!(app.hitl.is_some(), "moving the cursor decides nothing");
    assert!(app.session_tool_allow.is_empty(), "no grant until Enter");

    handle_event(&mut app, code(KeyCode::Enter), &tx).await;
    assert!(app.session_tool_allow.contains("write_file"));
    assert!(app.hitl.is_none(), "Enter resolves the gate");
    assert_eq!(app.input_text(), "", "no stray character");
}

/// The digit shortcut takes the same path as arrow+Enter, and `4` is the
/// deny row rather than a grant.
#[tokio::test]
async fn digit_shortcuts_pick_rows_directly() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    gate(&mut app);

    handle_event(&mut app, key('3'), &tx).await;
    assert!(app.auto_approve, "row 3 grants every tool");
    assert!(app.hitl.is_none());
    assert_eq!(app.input_text(), "", "the digit must not land as text");

    let mut app = App::test_fixture_unpersisted();
    app.auto_approve = false;
    gate(&mut app);
    handle_event(&mut app, key('4'), &tx).await;
    assert!(app.hitl.is_some(), "`4` moves to No so a reason can follow");
    assert_eq!(app.hitl_selected, 3);
    handle_event(&mut app, code(KeyCode::Enter), &tx).await;
    assert!(app.hitl.is_none(), "row 4 denies on Enter");
    assert!(app.session_tool_allow.is_empty());
    assert!(!app.auto_approve);
}

/// #1878: with auto-approve already on (the session default), row 3 changes
/// nothing, and the prompt that is still on screen is there because the call
/// is above the grant ceiling. Pressing the row must say so, instead of
/// teaching the operator that the menu is broken.
#[tokio::test]
async fn row_three_says_so_when_auto_was_already_on() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    assert!(app.auto_approve, "auto-approve is the session default");
    gate(&mut app);

    handle_event(&mut app, key('3'), &tx).await;

    assert!(app.hitl.is_none(), "the call itself is still approved");
    let said = app
        .messages
        .iter()
        .any(|m| m.text.contains("already on") && m.text.contains("still ask"));
    assert!(said, "row 3 must explain it changed nothing");
}

/// When auto was off, row 3 turns it on, and says what that does and does
/// not cover.
#[tokio::test]
async fn row_three_reports_turning_auto_on() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    app.auto_approve = false;
    gate(&mut app);

    handle_event(&mut app, key('3'), &tx).await;

    assert!(app.auto_approve);
    let said = app
        .messages
        .iter()
        .any(|m| m.text.contains("auto-approve on") && m.text.contains("still ask"));
    assert!(said, "turning auto on must be visible");
}

/// The menu's reason for existing: ↑/↓ and Enter cannot collide with typed
/// text, so a denial can carry the message the operator is writing, while
/// the digits step aside and stay ordinary characters.
#[tokio::test]
async fn menu_keys_stay_live_while_the_composer_has_text() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    app.auto_approve = false;
    gate(&mut app);

    type_str(&mut app, "use 1 worker", &tx).await;
    assert!(app.hitl.is_some(), "digits must not decide");
    assert!(app.session_tool_allow.is_empty());
    assert_eq!(app.input_text(), "use 1 worker", "text intact");

    handle_event(&mut app, code(KeyCode::Down), &tx).await;
    handle_event(&mut app, code(KeyCode::Down), &tx).await;
    handle_event(&mut app, code(KeyCode::Down), &tx).await;
    assert_eq!(app.hitl_selected, 3, "cursor still moves");
    handle_event(&mut app, code(KeyCode::Enter), &tx).await;
    assert!(app.hitl.is_none(), "Enter still decides");
}

/// `/auto off` used to clear only the blanket flag, so tools muted with
/// `[a]` kept skipping the gate while the CLI announced "tool calls ask
/// again". Nothing else ever cleared them: a grant was permanent for the
/// session, including one pressed by accident.
#[tokio::test]
async fn auto_off_revokes_per_tool_session_grants() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    app.auto_approve = true;
    app.session_tool_allow.insert("write_file".into());
    app.session_tool_allow.insert("bash".into());

    handle_slash(&mut app, SlashCmd::Auto(Some(false)), &tx).await;

    assert!(!app.auto_approve);
    assert!(
        app.session_tool_allow.is_empty(),
        "per-tool grants must be revoked too"
    );
    let said = app
        .messages
        .iter()
        .rev()
        .find(|m| m.role == Role::System)
        .map(|m| m.text.clone())
        .unwrap_or_default();
    assert!(
        said.contains("bash") && said.contains("write_file"),
        "{said}"
    );
}

/// A gate nobody answers is denied by the runtime on its own deadline and
/// the CLI is never told. The request used to sit in `app.hitl` forever,
/// so the status line kept asking for a decision on a dead request while
/// the transcript already said it had been denied.
#[test]
fn stale_gate_is_retired_so_the_status_line_stops_asking() {
    let mut app = App::test_fixture_unpersisted();
    gate(&mut app);

    // Fresh: nothing to retire.
    assert!(!expire_stale_hitl(&mut app));
    assert!(app.hitl.is_some());

    // Past the deadline but inside the grace: the runtime may still park it.
    if let Some(req) = &mut app.hitl {
        req.deadline = std::time::Instant::now() - std::time::Duration::from_secs(1);
    }
    assert!(
        !expire_stale_hitl(&mut app),
        "retired before the runtime spoke"
    );

    // Past deadline + grace: retired, and the operator is told why.
    if let Some(req) = &mut app.hitl {
        req.deadline = std::time::Instant::now()
            - crate::cmd::agent::cli::stream::HITL_LAPSE_GRACE
            - std::time::Duration::from_secs(1);
    }
    assert!(expire_stale_hitl(&mut app));
    assert!(app.hitl.is_none(), "status line must stop asking");
    let said = app
        .messages
        .iter()
        .rev()
        .find(|m| m.role == Role::System)
        .map(|m| m.text.clone())
        .unwrap_or_default();
    assert!(
        said.contains("write_file") && said.contains("timed out"),
        "{said}"
    );

    // Idempotent: nothing left to retire.
    assert!(!expire_stale_hitl(&mut app));
}

/// Option A, the manual-check failure: a reason that begins with `n` denied
/// on its first letter, because the composer was still empty when `n` landed.
/// Tab puts the cursor on "No" without deciding; from there every letter types.
#[tokio::test]
async fn a_reason_starting_with_n_or_y_types_once_on_the_no_row() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    app.auto_approve = false;
    gate(&mut app);

    handle_event(&mut app, code(KeyCode::Tab), &tx).await;
    assert_eq!(app.hitl_selected, 3, "Tab moves to the No row");
    assert!(app.hitl.is_some(), "Tab decides nothing");

    type_str(&mut app, "name it hello.txt instead", &tx).await;
    assert!(app.hitl.is_some(), "the leading `n` must not deny");
    assert_eq!(app.input_text(), "name it hello.txt instead");

    let mut app = App::test_fixture_unpersisted();
    app.auto_approve = false;
    gate(&mut app);
    handle_event(&mut app, key('4'), &tx).await;
    assert!(app.hitl.is_some(), "`4` moves to No, it does not deny");
    type_str(&mut app, "yes but 2 files", &tx).await;
    assert!(
        app.hitl.is_some(),
        "neither `y` nor a digit decides on the No row"
    );
    assert!(app.session_tool_allow.is_empty() && !app.auto_approve);
    assert_eq!(app.input_text(), "yes but 2 files");
}

/// The single-key answers are untouched while the cursor is NOT on No.
#[tokio::test]
async fn y_and_n_still_decide_from_the_default_row() {
    let (tx, _rx) = mpsc::channel(16);
    for (k, label) in [('y', "y approves"), ('n', "n denies")] {
        let mut app = App::test_fixture_unpersisted();
        app.auto_approve = false;
        gate(&mut app);
        handle_event(&mut app, key(k), &tx).await;
        assert!(app.hitl.is_none(), "{label}");
        assert_eq!(app.input_text(), "");
    }
}

/// Row 4 says `send "…" as the reason`, so Enter sends it: the reason goes to
/// the running turn as a steer and leaves the composer.
#[tokio::test]
async fn enter_on_no_sends_the_reason_to_the_turn() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    app.auto_approve = false;
    app.streaming = true;
    app.current_task_id = Some("t1".into());
    gate(&mut app);

    handle_event(&mut app, code(KeyCode::Tab), &tx).await;
    type_str(&mut app, "name it hello.txt instead", &tx).await;
    handle_event(&mut app, code(KeyCode::Enter), &tx).await;

    assert!(app.hitl.is_none(), "Enter on No denies");
    assert_eq!(app.input_text(), "", "the reason left the composer");
    let steered = app
        .messages
        .iter()
        .any(|m| m.text.contains("steering: name it hello.txt instead"));
    assert!(steered, "the reason must reach the turn");
}

/// #2770: a parked approval's countdown moves, so the original deadline no
/// longer retires it as "auto-denied"; requests not named keep theirs.
#[test]
fn approval_extended_moves_only_the_named_deadlines() {
    let mut app = App::test_fixture_unpersisted();
    gate(&mut app);
    let past = std::time::Instant::now() - std::time::Duration::from_secs(1);
    if let Some(req) = &mut app.hitl {
        req.deadline = past;
    }
    let mut queued = app.hitl.clone().unwrap();
    queued.hitl_id = "h2".into();
    app.hitl_queue.push_back(("t1".into(), queued.clone()));
    let mut other = queued;
    other.hitl_id = "h3".into();
    app.hitl_queue.push_back(("t1".into(), other));

    extend_hitl(
        &mut app,
        &["h1".into(), "h2".into()],
        7 * 24 * 3600 * 1000,
        crate::a2a_dial::ParkReason::Timeout,
    );

    assert!(
        !expire_stale_hitl(&mut app),
        "the original deadline must not retire it"
    );
    assert!(app.hitl.is_some());
    assert!(app.hitl_queue[0].1.deadline > std::time::Instant::now());
    assert_eq!(
        app.hitl_queue[1].1.deadline, past,
        "unnamed request is untouched"
    );
}

/// Review of #2835, order 1: the runtime's `approval_extended` arrives after
/// the deadline but before the CLI's grace runs out — the card never leaves
/// and is never reported as auto-denied.
#[test]
fn extension_inside_the_grace_keeps_the_card() {
    let mut app = App::test_fixture_unpersisted();
    gate(&mut app);
    if let Some(req) = &mut app.hitl {
        req.deadline = std::time::Instant::now() - std::time::Duration::from_millis(500);
    }
    assert!(!expire_stale_hitl(&mut app));
    extend_hitl(
        &mut app,
        &["h1".into()],
        7 * 24 * 3600 * 1000,
        crate::a2a_dial::ParkReason::Timeout,
    );
    assert!(app.hitl.is_some());
    assert!(!expire_stale_hitl(&mut app));
    assert!(
        !app.messages.iter().any(|m| m.text.contains("timed out")),
        "never told auto-denied"
    );
}

/// Review of #2835, order 2: the CLI already retired the card when the
/// extension lands (a stalled runtime) — the request comes back, answerable,
/// with the parked deadline; an extension for some other id restores nothing.
#[test]
fn extension_after_the_cli_retired_restores_the_card() {
    let mut app = App::test_fixture_unpersisted();
    gate(&mut app);
    if let Some(req) = &mut app.hitl {
        req.deadline = std::time::Instant::now()
            - crate::cmd::agent::cli::stream::HITL_LAPSE_GRACE
            - std::time::Duration::from_secs(1);
    }
    assert!(expire_stale_hitl(&mut app));
    assert!(app.hitl.is_none());

    extend_hitl(
        &mut app,
        &["other".into()],
        1000,
        crate::a2a_dial::ParkReason::Timeout,
    );
    assert!(app.hitl.is_none(), "unrelated id restores nothing");

    extend_hitl(
        &mut app,
        &["h1".into()],
        7 * 24 * 3600 * 1000,
        crate::a2a_dial::ParkReason::Timeout,
    );
    let req = app.hitl.as_ref().expect("restored");
    assert_eq!(req.hitl_id, "h1");
    assert!(req.deadline > std::time::Instant::now());
    assert!(app.hitl_lapsed.is_none());
    assert!(!expire_stale_hitl(&mut app));
}

/// Review of #2838: the line names why it parked — a move to the background
/// must not read as "nobody answered" — and ids this client never showed
/// leave nothing behind.
#[test]
fn approval_extended_line_names_the_reason() {
    let last = |app: &App| app.messages.last().map(|m| m.text.clone());
    let mut app = App::test_fixture_unpersisted();
    gate(&mut app);
    extend_hitl(
        &mut app,
        &["h1".into()],
        1000,
        crate::a2a_dial::ParkReason::Background,
    );
    let bg = last(&app).unwrap();
    assert!(bg.contains("in the background"), "{bg}");
    assert!(!bg.contains("nobody answered"), "{bg}");

    let mut app = App::test_fixture_unpersisted();
    gate(&mut app);
    extend_hitl(
        &mut app,
        &["h1".into()],
        1000,
        crate::a2a_dial::ParkReason::Timeout,
    );
    assert!(last(&app).unwrap().contains("nobody answered in time"));

    let mut app = App::test_fixture_unpersisted();
    gate(&mut app);
    let before = app.messages.len();
    extend_hitl(
        &mut app,
        &["not-ours".into()],
        1000,
        crate::a2a_dial::ParkReason::Timeout,
    );
    assert_eq!(app.messages.len(), before);
}

/// Re-review of #2838: a notice with no `reason` (an older runtime) or one
/// this client does not know, taken from the wire to the line shown, claims
/// neither "nobody answered" nor "in the background" — but still says the
/// approval is parked, not denied.
#[test]
fn approval_extended_without_a_known_reason_claims_neither() {
    let frames = [
        serde_json::json!({ "task_id": "t1", "hitl_ids": ["h1"], "timeout_ms": 1000 }),
        serde_json::json!({
            "task_id": "t1", "hitl_ids": ["h1"], "timeout_ms": 1000, "reason": "snoozed"
        }),
    ];
    for p in frames {
        let Some(crate::a2a_dial::StepEvent::ApprovalExtended {
            hitl_ids,
            timeout_ms,
            reason,
            ..
        }) = crate::a2a_dial::parse_approval_extended(&p)
        else {
            panic!("expected ApprovalExtended from {p}");
        };
        let mut app = App::test_fixture_unpersisted();
        gate(&mut app);
        extend_hitl(&mut app, &hitl_ids, timeout_ms, reason);
        let line = app.messages.last().map(|m| m.text.clone()).unwrap();
        assert!(line.contains("parked instead of denied"), "{line}");
        assert!(!line.contains("nobody answered"), "{line}");
        assert!(!line.contains("background"), "{line}");
    }
}

/// A card the CLI retires is not denied: the runtime parks it at the timeout
/// (#2770). The line must say it is still waiting and name the `/approve` /
/// `/deny` that answers it — never "auto-denied", which left the operator
/// with a spinning turn and no idea where to answer it.
#[test]
fn a_retired_card_says_how_to_answer_it_from_murmur() {
    let mut app = App::test_fixture_unpersisted();
    gate(&mut app);
    if let Some(req) = &mut app.hitl {
        req.hitl_id = "01a287ef-f540-7363-9dd0-1969ba9623f5".into();
        req.deadline = std::time::Instant::now()
            - crate::cmd::agent::cli::stream::HITL_LAPSE_GRACE
            - std::time::Duration::from_secs(1);
    }
    assert!(expire_stale_hitl(&mut app));
    let said = app
        .messages
        .iter()
        .rev()
        .find(|m| m.role == Role::System)
        .map(|m| m.text.clone())
        .unwrap_or_default();
    assert!(!said.contains("auto-denied"), "{said}");
    assert!(said.contains("/approve 01a287ef-f540"), "{said}");
    assert!(said.contains("/deny 01a287ef-f540"), "{said}");
}
