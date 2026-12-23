use super::super::persist::Session;
use super::super::slash_cmds::channel_switch::switch;
use super::super::stream_handler::handle_stream;
use super::*;
use mur_channel::turn_lease::{TurnLease, agent_history_dir, begin_turn};
use serde_json::json;

const RUNNING: &str = "still running";
const WAITING: &str = "waiting on you";

fn said(app: &App, needle: &str) -> bool {
    app.messages.iter().any(|m| m.text.contains(needle))
}

/// A second conversation holding one unanswered message.
fn other_channel(app: &App) -> String {
    let mut s = Session::create(&app.home, &app.agent).unwrap();
    s.append("user", "next", None, &[]).unwrap();
    s.channel_id().expect("created").to_string()
}

/// What the runtime holds while it answers a turn in `channel`.
fn run_turn(app: &App, channel: &str) -> TurnLease {
    let agent_home = app.home.join(mur_common::paths::AGENTS).join(&app.agent);
    begin_turn(&agent_history_dir(&agent_home), channel).unwrap()
}

fn parked_in(channel: &str) -> Parked {
    Parked::from_value(&json!({"pending": [
        {"hitl_id": "h1", "tool_name": "bash", "label": "bash: ls", "channel_id": channel},
    ]}))
}

#[tokio::test]
async fn switching_to_a_conversation_says_its_turn_still_runs() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    let id = other_channel(&app);
    let turn = run_turn(&app, &id);
    switch(&mut app, &tx, &id, "#2").await;
    assert!(said(&app, RUNNING));

    // Over: opening it again no longer says so.
    drop(turn);
    switch(&mut app, &tx, &id, "#2").await;
    assert!(!said(&app, RUNNING));
}

#[tokio::test]
async fn resuming_a_conversation_says_its_turn_still_runs() {
    let (tx, mut rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    let id = other_channel(&app);
    app.switch_channel(&id).unwrap();
    let _turn = run_turn(&app, &id);
    check_resumed(&app, &tx);
    let msg = rx.recv().await.expect("answered");
    handle_stream(&mut app, msg, &tx);
    assert!(said(&app, RUNNING));
}

#[test]
fn a_waiting_approval_is_named_instead_of_the_running_turn() {
    let mut app = App::test_fixture();
    let id = other_channel(&app);
    app.switch_channel(&id).unwrap();
    let state = OpenState {
        parked: parked_in(&id),
        running: true,
    };
    on_state(&mut app, &state, &id);
    assert!(said(&app, WAITING) && said(&app, "/approve"));
    assert!(!said(&app, RUNNING));
}

#[test]
fn a_late_answer_is_dropped() {
    let mut app = App::test_fixture();
    let id = other_channel(&app);
    let state = OpenState {
        parked: Parked::default(),
        running: true,
    };
    // Another conversation is in front.
    on_state(&mut app, &state, &id);
    assert!(!said(&app, RUNNING));
    // The user already sent a message here: the turn may be that one.
    app.switch_channel(&id).unwrap();
    app.streaming = true;
    on_state(&mut app, &state, &id);
    assert!(!said(&app, RUNNING));
}
