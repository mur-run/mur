//! HITL reviewer (spec §5.1): a turn is `Keystroke` only when the user wrote
//! its text. Agent-authored text placed in the composer — a `suggest_replies`
//! chooser pick, the reply ghost, a proposal chip — opens a `Generated` turn
//! unless the user replaced it (PR #2647 review, finding 1).

use super::super::*;
use crossterm::event::{KeyEvent, KeyEventState};
use mur_common::proposal::Proposal;

fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent {
        code,
        modifiers: KeyModifiers::NONE,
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

    app.clear_input();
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
