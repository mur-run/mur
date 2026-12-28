//! Enter while an approval card is open and the composer holds a draft.
//!
//! The card opens with the cursor on `Yes`, so an Enter meant to send the
//! draft used to approve the call instead, `rm -rf` included.
use super::super::*;
use crossterm::event::{KeyEvent, KeyEventState};

const HINT: &str = "not sent, and nothing approved";

fn risky(id: &str) -> stream::HitlRequest {
    request(id, "bash", serde_json::json!({ "command": "rm -rf build" }))
}

fn request(id: &str, tool: &str, input: serde_json::Value) -> stream::HitlRequest {
    stream::HitlRequest {
        hitl_id: id.into(),
        step_id: None,
        tool_name: tool.into(),
        tool_input: input,
        deadline: std::time::Instant::now() + std::time::Duration::from_secs(300),
        declared_risk: None,
        reviewer_eligible: false,
        reviewer_ineligible: None,
        track_root: None,
        turn_cwd: None,
        call: serde_json::Value::Null,
    }
}

fn app_with(auto: bool) -> App {
    let mut app = App::test_fixture_unpersisted();
    app.auto_approve = auto;
    app.streaming = true;
    app.current_task_id = Some("t1".into());
    app
}

/// Open a card the way the runtime does.
fn arrive(app: &mut App, req: stream::HitlRequest, tx: &mpsc::Sender<StreamMsg>) {
    let task_id = "t1".to_string();
    handle_stream(app, StreamMsg::Hitl { task_id, req }, tx);
}

async fn press(app: &mut App, code: KeyCode, tx: &mpsc::Sender<StreamMsg>) {
    let ev = Event::Key(KeyEvent {
        code,
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    });
    handle_event(app, ev, tx).await;
}

async fn type_str(app: &mut App, s: &str, tx: &mpsc::Sender<StreamMsg>) {
    for c in s.chars() {
        press(app, KeyCode::Char(c), tx).await;
    }
}

fn hints(app: &App) -> usize {
    app.messages
        .iter()
        .filter(|m| m.text.contains(HINT))
        .count()
}

/// `saw_hitl_this_turn` is set only on approval, so it tells an approval from
/// a denial; both close the card.
fn approved(app: &App) -> bool {
    app.hitl.is_none() && app.saw_hitl_this_turn
}

#[tokio::test]
async fn enter_on_a_draft_does_not_approve_a_card_that_popped_up() {
    for auto in [false, true] {
        let (tx, _rx) = mpsc::channel(16);
        let mut app = app_with(auto);
        type_str(&mut app, "also check the readme", &tx).await;
        arrive(&mut app, risky("h1"), &tx);

        press(&mut app, KeyCode::Enter, &tx).await;
        press(&mut app, KeyCode::Enter, &tx).await;

        assert!(app.hitl.is_some(), "auto={auto}: the card must stay open");
        assert!(!app.saw_hitl_this_turn, "auto={auto}: nothing was approved");
        assert_eq!(app.input_text(), "also check the readme", "draft kept");
        assert_eq!(hints(&app), 1, "said once, not once per Enter");
    }
}

#[tokio::test]
async fn enter_after_typing_a_command_over_a_card_does_not_approve() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = app_with(false);
    arrive(&mut app, risky("h1"), &tx);
    type_str(&mut app, "/auto on", &tx).await;

    press(&mut app, KeyCode::Enter, &tx).await;

    assert!(app.hitl.is_some() && !app.saw_hitl_this_turn);
    assert_eq!(hints(&app), 1);
}

/// A staged image is a message too, even with no caption typed.
#[tokio::test]
async fn enter_with_only_a_staged_image_does_not_approve() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = app_with(false);
    app.pending_image = Some(("image/png".into(), "AAAA".into()));
    arrive(&mut app, risky("h1"), &tx);

    press(&mut app, KeyCode::Enter, &tx).await;

    assert!(app.hitl.is_some() && !app.saw_hitl_this_turn);
    assert!(app.pending_image.is_some(), "image still staged");
}

/// The caption of a pasted image is a message too: its first letter must not
/// answer the card, nor its first digit widen the session's grants.
#[tokio::test]
async fn first_key_of_an_image_caption_types_instead_of_answering() {
    for c in ['y', 'Y', 'n', 'N', '1', '2', '3', '4'] {
        let (tx, _rx) = mpsc::channel(16);
        let mut app = app_with(false);
        app.pending_image = Some(("image/png".into(), "AAAA".into()));
        arrive(&mut app, risky("h1"), &tx);

        press(&mut app, KeyCode::Char(c), &tx).await;

        assert!(app.hitl.is_some(), "{c:?} answered the card");
        assert!(!app.saw_hitl_this_turn && !app.auto_approve, "{c:?}");
        assert!(app.session_tool_allow.is_empty(), "{c:?} granted a tool");
        assert_eq!(app.input_text(), c.to_string());
        assert!(app.pending_image.is_some(), "image still staged");
    }
}

/// With an image staged, arrows then Enter is still a way to approve.
#[tokio::test]
async fn arrows_then_enter_approve_over_a_staged_image() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = app_with(false);
    app.pending_image = Some(("image/png".into(), "AAAA".into()));
    arrive(&mut app, risky("h1"), &tx);

    press(&mut app, KeyCode::Up, &tx).await;
    press(&mut app, KeyCode::Enter, &tx).await;

    assert!(approved(&app));
    assert!(app.pending_image.is_some(), "image still staged");
}

#[tokio::test]
async fn enter_on_an_empty_composer_still_approves() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = app_with(false);
    arrive(&mut app, risky("h1"), &tx);
    press(&mut app, KeyCode::Enter, &tx).await;
    assert!(approved(&app));
}

/// The way through: an arrow makes the row a choice, even `↑` on `Yes`.
#[tokio::test]
async fn an_arrow_then_enter_answers_with_a_draft_in_place() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = app_with(false);
    type_str(&mut app, "draft", &tx).await;
    arrive(&mut app, risky("h1"), &tx);

    press(&mut app, KeyCode::Up, &tx).await;
    press(&mut app, KeyCode::Enter, &tx).await;

    assert!(approved(&app));
    assert_eq!(app.input_text(), "draft", "draft kept");
}

#[tokio::test]
async fn typing_after_the_arrow_makes_enter_ask_again() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = app_with(false);
    arrive(&mut app, risky("h1"), &tx);
    press(&mut app, KeyCode::Down, &tx).await;
    type_str(&mut app, "wait", &tx).await;

    press(&mut app, KeyCode::Enter, &tx).await;

    assert!(app.hitl.is_some() && !app.saw_hitl_this_turn);
    assert!(app.session_tool_allow.is_empty(), "no session grant either");
}

/// A choice made for one card must not carry over to the next one.
#[tokio::test]
async fn a_choice_does_not_carry_over_to_the_next_card() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = app_with(false);
    type_str(&mut app, "draft", &tx).await;
    arrive(&mut app, risky("h1"), &tx);
    arrive(&mut app, risky("h2"), &tx);
    press(&mut app, KeyCode::Up, &tx).await;
    press(&mut app, KeyCode::Enter, &tx).await;
    promote_queued_hitl(&mut app, &tx);
    assert_eq!(app.hitl.as_ref().map(|r| r.hitl_id.as_str()), Some("h2"));

    press(&mut app, KeyCode::Enter, &tx).await;

    assert_eq!(app.hitl.as_ref().map(|r| r.hitl_id.as_str()), Some("h2"));
}

/// The "No" row is where a reason is typed, so Enter there still denies.
#[tokio::test]
async fn a_reason_typed_on_the_no_row_still_denies_on_enter() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = app_with(false);
    arrive(&mut app, risky("h1"), &tx);
    press(&mut app, KeyCode::Tab, &tx).await;
    type_str(&mut app, "use a branch", &tx).await;
    press(&mut app, KeyCode::Enter, &tx).await;
    assert!(app.hitl.is_none() && !app.saw_hitl_this_turn, "denied");
}

/// `/auto on` over an open card answers only what auto mode may answer.
#[tokio::test]
async fn auto_on_leaves_a_risky_card_open_and_answers_an_ordinary_one() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = app_with(false);
    app.hitl = Some(risky("h1"));
    handle_slash(&mut app, SlashCmd::Auto(Some(true)), &tx).await;
    assert!(app.auto_approve);
    assert!(app.hitl.is_some(), "a destructive call still asks");
    let said = app.messages.iter().any(|m| m.text.contains("still ask"));
    assert!(said, "and the notice says so");

    let mut app = app_with(false);
    app.hitl = Some(request("h2", "write_file", serde_json::json!({})));
    handle_slash(&mut app, SlashCmd::Auto(Some(true)), &tx).await;
    assert!(approved(&app), "a write is within auto mode's reach");
}

/// Auto mode is the attached agent's, never a review member's.
#[tokio::test]
async fn auto_on_never_answers_a_review_members_card() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = app_with(false);
    app.hitl = Some(request("h1", "write_file", serde_json::json!({})));
    app.hitl_origin = crate::cmd::fleet::review::murmur::bridge::HitlOrigin::Review;
    handle_slash(&mut app, SlashCmd::Auto(Some(true)), &tx).await;
    assert!(app.hitl.is_some());
}
