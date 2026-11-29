//! HITL reviewer (spec §5.1): a turn is `Keystroke` only when the user wrote
//! its text. Agent-authored text placed in the composer — a `suggest_replies`
//! chooser pick, the reply ghost, a proposal chip — opens a `Generated` turn
//! unless the user replaced it (PR #2647 review, finding 1).

use super::super::*;
use crossterm::event::{KeyEvent, KeyEventState};
use mur_common::proposal::Proposal;

fn key(code: KeyCode) -> Event {
    key_with(code, KeyModifiers::NONE)
}

fn key_with(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    })
}

fn app_in(home: &tempfile::TempDir) -> App {
    crate::channel_writer::plant_identity_for(home.path(), "a");
    crate::channel_writer::plant_human_identity(home.path());
    let session = Session::create(home.path(), "a").unwrap();
    App::new(
        home.path().to_path_buf(),
        "a".into(),
        session,
        &super::super::theme::ANSI,
    )
}

/// Open the agent's reply chooser with `items`, as `reveal_suggestions` does.
fn offer_chooser(app: &mut App, items: &[&str]) {
    app.pending_suggestions = items
        .iter()
        .map(|t| suggest::Suggestion {
            text: (*t).into(),
            desc: None,
        })
        .collect();
    app.reveal_suggestions();
    assert!(app.completion.as_ref().is_some_and(|c| c.spaced));
}

fn origin_of_current(app: &App) -> Option<TurnOrigin> {
    let task = app.current_task_id.clone().expect("a turn started");
    app.reviewer.origin(&task)
}

#[tokio::test]
async fn a_chooser_digit_pick_opens_a_generated_turn() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    offer_chooser(&mut app, &["delete target/", "keep it"]);

    handle_event(&mut app, key(KeyCode::Char('1')), &tx).await;

    assert_eq!(origin_of_current(&app), Some(TurnOrigin::Generated));
    let task = app.current_task_id.clone().unwrap();
    assert_eq!(app.reviewer.trusted_messages(&task), None);
}

#[tokio::test]
async fn a_chooser_enter_pick_opens_a_generated_turn() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    offer_chooser(&mut app, &["delete target/", "keep it"]);

    handle_event(&mut app, key(KeyCode::Enter), &tx).await;

    assert_eq!(origin_of_current(&app), Some(TurnOrigin::Generated));
}

#[tokio::test]
async fn a_ghost_filled_by_tab_then_sent_opens_a_generated_turn() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    app.proposal = Some(Proposal::reply("rm -rf build"));

    handle_event(&mut app, key(KeyCode::Tab), &tx).await;
    assert_eq!(app.input_text(), "rm -rf build");
    handle_event(&mut app, key(KeyCode::Enter), &tx).await;

    assert_eq!(origin_of_current(&app), Some(TurnOrigin::Generated));
}

#[tokio::test]
async fn agent_text_the_user_only_added_to_stays_generated() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    offer_chooser(&mut app, &["delete target/", "keep it"]);
    handle_event(&mut app, key(KeyCode::Tab), &tx).await;
    for c in " now".chars() {
        handle_event(&mut app, key(KeyCode::Char(c)), &tx).await;
    }
    handle_event(&mut app, key(KeyCode::Enter), &tx).await;

    assert_eq!(origin_of_current(&app), Some(TurnOrigin::Generated));
}

#[tokio::test]
async fn agent_text_the_user_replaced_is_a_keystroke_turn() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    app.proposal = Some(Proposal::reply("rm -rf build"));
    handle_event(&mut app, key(KeyCode::Tab), &tx).await;

    for _ in 0.."rm -rf build".len() {
        handle_event(&mut app, key(KeyCode::Backspace), &tx).await;
    }
    for c in "tidy up".chars() {
        handle_event(&mut app, key(KeyCode::Char(c)), &tx).await;
    }
    handle_event(&mut app, key(KeyCode::Enter), &tx).await;

    assert_eq!(origin_of_current(&app), Some(TurnOrigin::Keystroke));
}

#[tokio::test]
async fn agent_text_is_forgotten_once_a_turn_is_sent() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    offer_chooser(&mut app, &["yes", "no"]);
    handle_event(&mut app, key(KeyCode::Char('1')), &tx).await;
    app.streaming = false;

    app.set_input("yes please, go ahead");
    handle_event(&mut app, key(KeyCode::Enter), &tx).await;

    assert_eq!(
        origin_of_current(&app),
        Some(TurnOrigin::Keystroke),
        "the earlier pick does not taint a later typed turn"
    );
}

async fn type_str(app: &mut App, text: &str, tx: &mpsc::Sender<StreamMsg>) {
    for c in text.chars() {
        handle_event(app, key(KeyCode::Char(c)), tx).await;
    }
}

/// Pick the first chooser option (opens a `Generated` turn) and let it end.
async fn send_a_pick(app: &mut App, pick: &str, tx: &mpsc::Sender<StreamMsg>) {
    offer_chooser(app, &[pick, "no"]);
    handle_event(app, key(KeyCode::Char('1')), tx).await;
    assert_eq!(origin_of_current(app), Some(TurnOrigin::Generated));
}

/// S1: one changed character leaves the rest of the agent's words in place.
#[tokio::test]
async fn editing_one_character_of_agent_text_stays_generated() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    app.proposal = Some(Proposal::reply("rm -rf build"));
    handle_event(&mut app, key(KeyCode::Tab), &tx).await;
    handle_event(&mut app, key(KeyCode::Backspace), &tx).await;
    type_str(&mut app, "s", &tx).await;
    assert_eq!(app.input_text(), "rm -rf buils");

    handle_event(&mut app, key(KeyCode::Enter), &tx).await;

    assert_eq!(origin_of_current(&app), Some(TurnOrigin::Generated));
}

/// B1: a skill pick is rewritten to `Use the `x` skill.` before it is sent;
/// the origin is read from the composer, before the rewrite.
#[tokio::test]
async fn a_skill_chip_rewritten_before_send_stays_generated() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    app.skills = vec![complete::Candidate {
        display: "/deploy".into(),
        insert: "/deploy ".into(),
        desc: String::new(),
        has_children: false,
    }];
    offer_chooser(&mut app, &["/deploy prod", "no"]);

    handle_event(&mut app, key(KeyCode::Char('1')), &tx).await;

    assert_eq!(
        app.last_sent.as_deref(),
        Some("Use the `deploy` skill. prod")
    );
    assert_eq!(origin_of_current(&app), Some(TurnOrigin::Generated));
}

/// B2: Esc-Esc puts a `Generated` turn's text back; resending it is still
/// the agent's text.
#[tokio::test]
async fn an_esc_restored_pick_stays_generated() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    send_a_pick(&mut app, "delete target/", &tx).await;

    handle_event(&mut app, key(KeyCode::Esc), &tx).await;
    handle_event(&mut app, key(KeyCode::Esc), &tx).await;
    assert_eq!(app.input_text(), "delete target/", "message restored");
    handle_event(&mut app, key(KeyCode::Enter), &tx).await;

    assert_eq!(origin_of_current(&app), Some(TurnOrigin::Generated));
}

/// B2: ↑ recall of a picked reply.
#[tokio::test]
async fn a_history_recalled_pick_stays_generated() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    send_a_pick(&mut app, "delete target/", &tx).await;
    app.streaming = false;

    handle_event(&mut app, key(KeyCode::Up), &tx).await;
    assert_eq!(app.input_text(), "delete target/");
    handle_event(&mut app, key(KeyCode::Enter), &tx).await;

    assert_eq!(origin_of_current(&app), Some(TurnOrigin::Generated));
}

/// B2: Ctrl+R refills `last_sent` after an expired approval.
#[tokio::test]
async fn a_ctrl_r_retried_pick_stays_generated() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    send_a_pick(&mut app, "delete target/", &tx).await;
    app.streaming = false;
    app.expired_retry = app.last_sent.clone();

    handle_event(
        &mut app,
        key_with(KeyCode::Char('r'), KeyModifiers::CONTROL),
        &tx,
    )
    .await;
    assert_eq!(app.input_text(), "delete target/");
    handle_event(&mut app, key(KeyCode::Enter), &tx).await;

    assert_eq!(origin_of_current(&app), Some(TurnOrigin::Generated));
}

/// The user's own typed line, recalled with ↑, is still theirs.
#[tokio::test]
async fn a_history_recalled_typed_line_stays_keystroke() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    type_str(&mut app, "list the files", &tx).await;
    handle_event(&mut app, key(KeyCode::Enter), &tx).await;
    assert_eq!(origin_of_current(&app), Some(TurnOrigin::Keystroke));
    app.streaming = false;

    handle_event(&mut app, key(KeyCode::Up), &tx).await;
    handle_event(&mut app, key(KeyCode::Enter), &tx).await;

    assert_eq!(origin_of_current(&app), Some(TurnOrigin::Keystroke));
}

/// Fail closed: a line from an earlier session's history has no recorded
/// origin, so recalling it is not trusted.
#[tokio::test]
async fn a_history_line_from_an_earlier_session_is_generated() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    app.history_record("delete target/");

    handle_event(&mut app, key(KeyCode::Up), &tx).await;
    handle_event(&mut app, key(KeyCode::Enter), &tx).await;

    assert_eq!(origin_of_current(&app), Some(TurnOrigin::Generated));
}
