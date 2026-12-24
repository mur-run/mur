use super::super::persist::Session;
use super::super::slash_cmds::channel_switch::{switch, switch_prepared};
use super::super::stream_handler::handle_stream;
use super::*;
use mur_channel::turn_lease::{TurnLease, agent_history_dir, begin_turn};
use serde_json::json;

const RUNNING: &str = "still running";
const WAITING: &str = "waiting on you";
const JUST_ENDED: &str = "just ended";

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
    check_opened(&app, &tx);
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
    announce(&mut app, &state, &id);
    assert!(said(&app, WAITING) && said(&app, "/approve"));
    assert!(!said(&app, RUNNING));
}

/// A resumed conversation whose turn runs, and the lookup's answer for it,
/// not handled yet.
async fn resumed_mid_turn() -> (App, String, TurnLease, StreamMsg, mpsc::Sender<StreamMsg>) {
    let (tx, mut rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    let id = other_channel(&app);
    app.switch_channel(&id).unwrap();
    let turn = run_turn(&app, &id);
    check_opened(&app, &tx);
    let msg = rx.recv().await.expect("answered");
    (app, id, turn, msg, tx)
}

#[tokio::test]
async fn a_late_answer_is_dropped_once_a_message_was_sent() {
    let (mut app, _id, _turn, msg, tx) = resumed_mid_turn().await;
    // Sent and already over: nothing streams any more.
    app.begin_user_turn("hi").expect("persisted");
    app.streaming = false;
    handle_stream(&mut app, msg, &tx);
    assert!(!said(&app, RUNNING));
}

#[tokio::test]
async fn a_late_answer_is_dropped_in_another_conversation() {
    let (mut app, _id, _turn, msg, tx) = resumed_mid_turn().await;
    let other = other_channel(&app);
    app.switch_channel(&other).unwrap();
    handle_stream(&mut app, msg, &tx);
    assert!(!said(&app, RUNNING));
}

#[tokio::test]
async fn a_late_answer_is_dropped_after_leaving_and_coming_back() {
    let (mut app, id, _turn, msg, tx) = resumed_mid_turn().await;
    let other = other_channel(&app);
    app.switch_channel(&other).unwrap();
    app.switch_channel(&id).unwrap();
    handle_stream(&mut app, msg, &tx);
    assert!(!said(&app, RUNNING));
}

/// The reply can land after the transcript was read: neither shown nor, with
/// the lease gone, announced.
#[tokio::test]
async fn a_turn_that_ends_while_switching_is_said() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    let id = other_channel(&app);
    let turn = run_turn(&app, &id);
    let prepared = app.prepare_channel(&id).unwrap();
    drop(turn);
    switch_prepared(&mut app, &tx, prepared, &id, "#2").await;
    assert!(said(&app, JUST_ENDED) && !said(&app, RUNNING));

    // Opened again, it is up to date.
    switch(&mut app, &tx, &id, "#2").await;
    assert!(!said(&app, JUST_ENDED));
}

#[tokio::test]
async fn a_turn_that_ends_while_resuming_is_said() {
    let (tx, mut rx) = mpsc::channel(16);
    let app = App::test_fixture();
    let id = other_channel(&app);
    let turn = run_turn(&app, &id);
    let ansi = &super::super::theme::ANSI;
    let mut resumed = super::super::term::build_app(&app.home, &app.agent, true, ansi).unwrap();
    drop(turn);
    check_opened(&resumed, &tx);
    let msg = rx.recv().await.expect("answered");
    handle_stream(&mut resumed, msg, &tx);
    assert!(said(&resumed, JUST_ENDED) && !said(&resumed, RUNNING));
}

/// A bare `@agent#N` opens a conversation too.
#[tokio::test]
async fn a_bare_mention_switch_says_the_turn_still_runs() {
    let (tx, mut rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    let id = other_channel(&app);
    let _turn = run_turn(&app, &id);
    let n = mur_channel::ChannelService::open(&app.home)
        .unwrap()
        .index()
        .ordinal_of(&id)
        .unwrap()
        .expect("numbered");
    // A mention only resolves to an agent that has a profile.
    let agent_home = app.home.join(mur_common::paths::AGENTS).join(&app.agent);
    std::fs::write(agent_home.join("profile.yaml"), "name: a\n").unwrap();
    let line = format!("@{}#{n}", app.agent);

    app.set_input(&line);
    super::super::turn::submit(&mut app, &tx).await;
    assert_eq!(app.channel.as_ref().map(|c| c.id.as_str()), Some(&*id));
    let wait = std::time::Duration::from_secs(10);
    let msg = tokio::time::timeout(wait, rx.recv())
        .await
        .expect("the switch looked")
        .expect("answered");
    handle_stream(&mut app, msg, &tx);
    assert!(said(&app, RUNNING));

    // Already in front: nothing was opened, so nothing is looked up. The
    // lookup thread holds a sender, so a closed queue proves there is none.
    app.set_input(&line);
    super::super::turn::submit(&mut app, &tx).await;
    drop(tx);
    let msg = tokio::time::timeout(wait, rx.recv()).await.expect("closed");
    assert!(msg.is_none());
}

/// This murmur reloads the pane when its own background turn ends, so there
/// is nothing for the user to run.
#[test]
fn a_background_turn_of_this_murmur_needs_no_recheck() {
    use super::super::bg_turn::{BgTurn, Owner};
    let mut app = App::test_fixture();
    let id = other_channel(&app);
    app.switch_channel(&id).unwrap();
    app.bg_turns.insert(BgTurn {
        task_id: "t".into(),
        channel_id: id.clone(),
        started: std::time::Instant::now(),
        owner: Owner::Runtime,
        ended: None,
        reply_to_seq: None,
    });
    let state = OpenState {
        running: true,
        ..Default::default()
    };
    announce(&mut app, &state, &id);
    assert!(said(&app, RUNNING) && !said(&app, "checks again"));
}
