//! A foreground turn the model declined says what to do about it, on screen
//! and in the marker murmur writes for it. Both used to carry the bare error:
//! only a backgrounded turn's marker went through `failed_turn_remedy`, so
//! the conversation in front never showed the advice at all.

use super::super::*;
use mur_common::channel::{MODEL_REFUSED_PREFIX, MODEL_REFUSED_REMEDY};
use serde_json::json;

fn refusal() -> String {
    format!("{MODEL_REFUSED_PREFIX}: the model declined to answer")
}

/// Run one front turn to a failed task the runtime remembered.
fn fail_front_turn(app: &mut App, message: &str) {
    let (tx, _rx) = mpsc::channel(16);
    let task_id = app.begin_user_turn("do the thing").expect("persisted");
    let task = json!({
        "id": task_id,
        "state": "failed",
        "error": {"message": message},
        "usage": {"remembered": true},
    });
    let done = StreamMsg::Done {
        task_id,
        task: Box::new(task),
    };
    handle_stream(app, done, &tx);
}

/// What the transcript shows for the failure.
fn error_line(app: &App) -> String {
    app.messages
        .iter()
        .find(|m| m.text.starts_with("error: "))
        .map(|m| m.text.clone())
        .expect("an error line")
}

/// The agent lines murmur wrote to the pane's channel.
fn agent_lines(app: &App) -> Vec<String> {
    let channel = app.channel.as_ref().expect("channel").id.clone();
    super::super::persist::load(&app.home, &channel, &app.agent)
        .unwrap()
        .into_iter()
        .filter(|t| t.role == "agent")
        .map(|t| t.text)
        .collect()
}

#[tokio::test]
async fn a_refused_foreground_turn_says_what_to_do() {
    let mut app = App::test_fixture();
    fail_front_turn(&mut app, &refusal());

    let shown = error_line(&app);
    assert!(shown.contains(&refusal()), "{shown}");
    assert!(shown.contains(MODEL_REFUSED_REMEDY), "{shown}");

    let lines = agent_lines(&app);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("turn ended: "), "{}", lines[0]);
    assert!(lines[0].contains(MODEL_REFUSED_REMEDY), "{}", lines[0]);
}

#[tokio::test]
async fn any_other_failure_is_shown_and_written_as_before() {
    let mut app = App::test_fixture();
    fail_front_turn(&mut app, "rate limited");

    assert_eq!(error_line(&app), "error: rate limited");
    assert_eq!(agent_lines(&app), vec!["turn ended: rate limited"]);
}
