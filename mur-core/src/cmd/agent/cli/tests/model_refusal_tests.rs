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

/// Which agent lines of the pane's channel later turns leave out.
fn declined_lines(app: &App, channel: &str) -> Vec<bool> {
    mur_channel::ChannelService::open(&app.home)
        .unwrap()
        .load_events(channel)
        .unwrap()
        .iter()
        .filter(|e| matches!(e.actor, mur_common::channel::ChannelActor::Agent { .. }))
        .map(|e| mur_common::channel::is_declined_reply(&e.payload))
        .collect()
}

/// #3157: a refusal after shown text completes the turn, so only the mark in
/// its usage says so. Murmur carries it into the log in front and when it
/// writes a backgrounded turn's reply; a reply that quotes the marker is not
/// one.
#[tokio::test]
async fn a_reply_the_model_declined_to_finish_is_marked_in_the_log() {
    let text = format!(
        "half{}",
        mur_common::channel::MODEL_REFUSED_TRUNCATION_MARKER
    );
    for background in [false, true] {
        for declined in [true, false] {
            let (tx, _rx) = mpsc::channel(16);
            let mut app = App::test_fixture();
            let task_id = app.begin_user_turn("do the thing").expect("persisted");
            let channel = app.channel.as_ref().expect("channel").id.clone();
            let mut usage = json!({"input_tokens": 1});
            if declined {
                usage[mur_common::channel::DECLINED_KEY] = true.into();
            }
            let done = StreamMsg::Done {
                task_id: task_id.clone(),
                task: Box::new(json!({
                    "id": task_id,
                    "state": "completed",
                    "messages": [{"role": "agent", "parts": [{"kind": "text", "text": text}]}],
                    "usage": usage,
                })),
            };
            if background {
                bg_turn::detach_turn(&mut app, &tx).unwrap();
                let refused = StreamMsg::BgResult {
                    task_id,
                    result: Err("refused".into()),
                };
                handle_stream(&mut app, refused, &tx);
            }
            handle_stream(&mut app, done, &tx);
            assert_eq!(
                declined_lines(&app, &channel),
                [declined],
                "background={background}"
            );
        }
    }
}
