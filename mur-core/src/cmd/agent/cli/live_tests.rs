//! The pane shows what others write into its conversation, exactly once, and
//! never repeats what it drew itself.

use std::time::Instant;

use super::super::app::{App, Role};
use super::super::persist::Session;

/// A pane whose first turn is over, and its channel.
fn after_one_turn() -> (App, String) {
    let mut app = App::test_fixture();
    let task = app.begin_user_turn("remind me at ten").expect("persisted");
    app.finish_agent_turn("will do".into(), Some(task));
    let channel = app.channel.as_ref().expect("channel").id.clone();
    (app, channel)
}

/// Append as another writer (the scheduler, the Hub, a second murmur) would:
/// through a handle this pane knows nothing about.
fn other_writer(app: &App, channel: &str, role: &str, text: &str) -> u64 {
    Session::open_existing(&app.home, &app.agent, channel)
        .unwrap()
        .append(role, text, None, &[])
        .unwrap()
}

fn count(app: &App, role: Role, text: &str) -> usize {
    app.messages
        .iter()
        .filter(|m| m.role == role && m.text == text)
        .count()
}

#[test]
fn a_reminder_shows_once_in_the_open_conversation() {
    let (mut app, channel) = after_one_turn();
    app.poll_live(Instant::now());
    other_writer(&app, &channel, "agent", "it is ten");
    app.poll_live(Instant::now());
    app.poll_live(Instant::now());
    assert_eq!(count(&app, Role::Agent, "it is ten"), 1);
}

#[test]
fn the_panes_own_turns_are_not_repeated() {
    let (mut app, _) = after_one_turn();
    let before = app.messages.len();
    app.poll_live(Instant::now());
    assert_eq!(app.messages.len(), before);
    assert_eq!(count(&app, Role::User, "remind me at ten"), 1);
    assert_eq!(count(&app, Role::Agent, "will do"), 1);
}

/// The other writer's event has a LOWER seq than this pane's reply, so a
/// cursor that jumped to the pane's last write would lose it.
#[test]
fn a_message_landing_mid_turn_waits_for_the_turn_and_is_not_lost() {
    let (mut app, channel) = after_one_turn();
    let task = app.begin_user_turn("next").expect("persisted");
    other_writer(&app, &channel, "agent", "it is ten");
    app.poll_live(Instant::now());
    assert_eq!(
        count(&app, Role::Agent, "it is ten"),
        0,
        "held while a turn owns the transcript"
    );
    app.finish_agent_turn("done".into(), Some(task));
    app.poll_live(Instant::now());
    assert_eq!(count(&app, Role::Agent, "it is ten"), 1);
    assert_eq!(count(&app, Role::Agent, "done"), 1);
    assert_eq!(count(&app, Role::User, "next"), 1);
}

#[test]
fn reopening_a_conversation_does_not_replay_it() {
    let (mut app, channel) = after_one_turn();
    other_writer(&app, &channel, "agent", "it is ten");
    app.switch_channel(&channel).unwrap();
    app.poll_live(Instant::now());
    assert_eq!(count(&app, Role::Agent, "it is ten"), 1);
    assert_eq!(count(&app, Role::Agent, "will do"), 1);
    other_writer(&app, &channel, "agent", "it is eleven");
    app.poll_live(Instant::now());
    assert_eq!(count(&app, Role::Agent, "it is eleven"), 1);
}

#[test]
fn a_resumed_session_tails_from_what_it_loaded() {
    let (app, channel) = after_one_turn();
    let mut resumed =
        super::super::term::build_app(&app.home, &app.agent, true, app.theme).unwrap();
    assert_eq!(resumed.channel.as_ref().unwrap().id, channel);
    resumed.poll_live(Instant::now());
    assert_eq!(count(&resumed, Role::Agent, "will do"), 1);
    other_writer(&resumed, &channel, "agent", "it is ten");
    resumed.poll_live(Instant::now());
    assert_eq!(count(&resumed, Role::Agent, "it is ten"), 1);
}

/// A handle opened without saying what is on screen must stay quiet rather
/// than print the whole log.
#[test]
fn an_existing_channel_is_not_tailed_until_its_position_is_known() {
    let (app, channel) = after_one_turn();
    let mut session = Session::open_existing(&app.home, &app.agent, &channel).unwrap();
    assert!(session.next_live_poll().is_none());
    assert!(session.poll_live(Instant::now()).unwrap().turns.is_empty());
}

#[test]
fn another_windows_user_message_shows_but_is_not_this_composers_history() {
    let (mut app, channel) = after_one_turn();
    let recalled = app.sent_history.len();
    other_writer(&app, &channel, "user", "typed in the Hub");
    app.poll_live(Instant::now());
    assert_eq!(count(&app, Role::User, "typed in the Hub"), 1);
    assert_eq!(app.sent_history.len(), recalled);
}

#[test]
fn a_message_withdrawn_before_the_poll_never_shows() {
    let (mut app, channel) = after_one_turn();
    let seq = other_writer(&app, &channel, "user", "never mind");
    Session::open_existing(&app.home, &app.agent, &channel)
        .unwrap()
        .retract(&channel, seq)
        .unwrap();
    app.poll_live(Instant::now());
    assert_eq!(count(&app, Role::User, "never mind"), 0);
}

#[test]
fn a_new_conversation_leaves_the_old_channel_behind() {
    let (mut app, channel) = after_one_turn();
    let fresh = Session::create(&app.home, &app.agent).unwrap();
    app.start_new_session(fresh);
    other_writer(&app, &channel, "agent", "it is ten");
    app.poll_live(Instant::now());
    assert_eq!(count(&app, Role::Agent, "it is ten"), 0);
}

/// Reading back what someone wrote must not pull a reader off the lines they
/// scrolled up to.
#[test]
fn a_live_message_does_not_move_a_scrolled_view() {
    let (mut app, channel) = after_one_turn();
    app.scroll_back = 5;
    other_writer(&app, &channel, "agent", "it is ten");
    app.poll_live(Instant::now());
    assert_eq!(app.scroll_back, 5);
}
