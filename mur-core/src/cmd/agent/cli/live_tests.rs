//! The pane shows what others write into its conversation, exactly once, and
//! never repeats what it drew itself.

use std::time::Instant;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;
use ratatui::{Terminal, TerminalOptions, Viewport};

use super::super::app::{App, RenderMode, Role};
use super::super::key_dispatch::handle_event;
use super::super::persist::{Session, TurnRecord};
use super::super::ui::{flush_finished, render};

const COLS: u16 = 80;
const ROWS: u16 = 40;
const VIEWPORT: u16 = 20;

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

fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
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

/// The rows above the composer, as a real frame paints them.
fn transcript_rows(app: &mut App, term: &mut Terminal<TestBackend>) -> Vec<String> {
    flush_finished(term, app, VIEWPORT).unwrap();
    term.draw(|f| render(f, app)).unwrap();
    let buf = term.backend().buffer();
    let rows: Vec<String> = (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();
    let composer = rows
        .iter()
        .position(|r| r.contains("draft 0"))
        .unwrap_or_else(|| panic!("no composer:\n{}", rows.join("\n")));
    rows[..composer].to_vec()
}

/// What someone else writes must not move the lines a reader scrolled up to.
/// Checked on the painted rows: `scroll_back` counts from the bottom, so the
/// same number over a longer transcript is a different view.
#[test]
fn a_live_message_does_not_move_a_scrolled_view() {
    let (mut app, channel) = after_one_turn();
    app.render_mode = RenderMode::Inline;
    app.width = COLS;
    let mut term = Terminal::with_options(
        TestBackend::new(COLS, ROWS),
        TerminalOptions {
            viewport: Viewport::Inline(VIEWPORT),
        },
    )
    .unwrap();
    app.load_history(
        (0..12)
            .map(|i| TurnRecord {
                ts: String::new(),
                role: "user".into(),
                text: format!("line {i}"),
                task_id: None,
            })
            .collect(),
    );
    // A multi-line draft takes rows from the band without flushing them, which
    // is what leaves a settled transcript something to scroll.
    let draft: Vec<String> = (0..7).map(|i| format!("draft {i}")).collect();
    app.set_input(&draft.join("\n"));
    transcript_rows(&mut app, &mut term);
    app.scroll_back = 3;
    let before = transcript_rows(&mut app, &mut term);
    assert_eq!(app.scroll_back, 3, "the view really is scrolled");

    other_writer(&app, &channel, "agent", "it is ten");
    app.poll_live(Instant::now());
    assert_eq!(transcript_rows(&mut app, &mut term), before);
    assert!(app.next_live_poll().is_none(), "no idle wake while held");

    app.scroll_back = 0;
    assert!(app.next_live_poll().is_some());
    app.poll_live(Instant::now());
    let after = transcript_rows(&mut app, &mut term).join("\n");
    assert!(after.contains("it is ten"), "{after}");
    assert_eq!(count(&app, Role::Agent, "it is ten"), 1);
}

fn unread(app: &App, channel: &str) -> usize {
    mur_channel::ChannelService::open(&app.home)
        .unwrap()
        .list_conversations(mur_channel::ConversationQuery::default())
        .unwrap()
        .into_iter()
        .find(|c| c.id == channel)
        .expect("listed")
        .unread
}

#[tokio::test]
async fn a_message_shown_unfocused_is_read_once_focus_returns() {
    let (mut app, channel) = after_one_turn();
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    app.poll_live(Instant::now());
    handle_event(&mut app, Event::FocusLost, &tx).await;
    other_writer(&app, &channel, "agent", "it is ten");
    app.poll_live(Instant::now());
    assert_eq!(count(&app, Role::Agent, "it is ten"), 1);
    assert_eq!(unread(&app, &channel), 1, "nobody was looking");
    handle_event(&mut app, Event::FocusGained, &tx).await;
    assert_eq!(unread(&app, &channel), 0);
}

/// Focus returning reads what is on screen, not what arrived since.
#[tokio::test]
async fn focus_does_not_mark_a_message_that_is_not_shown_yet() {
    let (mut app, channel) = after_one_turn();
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    app.poll_live(Instant::now());
    handle_event(&mut app, Event::FocusLost, &tx).await;
    other_writer(&app, &channel, "agent", "it is ten");
    handle_event(&mut app, Event::FocusGained, &tx).await;
    assert_eq!(unread(&app, &channel), 1);
}

/// Block the head's temp file: the old head still reads, the event line lands,
/// and sealing it fails. (An unreadable head refuses a human line up front.)
fn jam_head(app: &App, channel: &str) {
    let heads = mur_channel::anchor::heads_dir(&app.home);
    let head = mur_channel::head_io::head_path(&heads, channel).unwrap();
    let mut tmp = head.into_os_string();
    tmp.push(".tmp");
    std::fs::create_dir_all(tmp).unwrap();
}

#[test]
fn a_turn_written_but_not_sealed_is_sent_and_not_shown_twice() {
    let (mut app, channel) = after_one_turn();
    jam_head(&app, &channel);
    let task = app
        .begin_user_turn("next")
        .expect("the message is in the log, so the turn goes on");
    app.finish_agent_turn("done".into(), Some(task));
    app.poll_live(Instant::now());
    assert_eq!(count(&app, Role::User, "next"), 1);
    assert_eq!(count(&app, Role::Agent, "done"), 1);
    let warned = app
        .messages
        .iter()
        .filter(|m| m.role == Role::System && m.text.contains("could not be sealed"))
        .count();
    assert_eq!(warned, 1, "said once, not every turn");
}

/// The first typed line enrolls the owner before it. When sealing THAT record
/// fails, the message itself was never written and must not count as sent.
#[test]
fn a_failed_owner_enrollment_is_not_mistaken_for_the_message() {
    let mut app = App::test_fixture();
    let id = uuid::Uuid::now_v7().to_string();
    app.session = Session::create_with_id(&app.home, &app.agent, &id).unwrap();
    jam_head(&app, &id);
    assert!(app.begin_user_turn("hello").is_none());
    let kinds: Vec<_> = mur_channel::ChannelStore::new(&app.home)
        .load_events(&id)
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(
        kinds,
        [mur_common::channel::EventKind::OwnerKeyEnrolled],
        "the owner record landed, the message did not"
    );
    assert_eq!(count(&app, Role::User, "hello"), 0);
}

#[test]
fn opening_the_followed_conversation_stops_following_it() {
    let (mut app, channel) = after_one_turn();
    let fresh = Session::create(&app.home, &app.agent).unwrap();
    app.start_new_session(fresh);
    app.start_follow(&channel, "#x", Instant::now()).unwrap();
    app.switch_channel(&channel).unwrap();
    assert!(app.follow.is_none());
    other_writer(&app, &channel, "agent", "it is ten");
    app.poll_follow(Instant::now());
    app.poll_live(Instant::now());
    let shown = app
        .messages
        .iter()
        .filter(|m| m.text.contains("it is ten"))
        .count();
    assert_eq!(shown, 1);
}

#[test]
fn opening_another_conversation_keeps_the_follow() {
    let (mut app, followed) = after_one_turn();
    let fresh = Session::create(&app.home, &app.agent).unwrap();
    app.start_new_session(fresh);
    let task = app.begin_user_turn("elsewhere").expect("persisted");
    app.finish_agent_turn("ok".into(), Some(task));
    let other = app.channel.as_ref().unwrap().id.clone();
    app.start_follow(&followed, "#x", Instant::now()).unwrap();
    app.switch_channel(&other).unwrap();
    assert!(app.follow.is_some());
}

/// Ctrl+O paints a snapshot over the conversation: what arrives behind it is
/// neither on screen nor read until the view closes.
#[tokio::test]
async fn a_message_behind_the_full_screen_view_waits_and_stays_unread() {
    let (mut app, channel) = after_one_turn();
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    app.poll_live(Instant::now());
    super::super::open_overlay(&mut app, "snapshot".into(), None);
    other_writer(&app, &channel, "agent", "it is ten");
    app.poll_live(Instant::now());
    assert_eq!(count(&app, Role::Agent, "it is ten"), 0);
    assert_eq!(unread(&app, &channel), 1);
    assert!(app.next_live_poll().is_none(), "no idle wake while held");

    handle_event(&mut app, key(KeyCode::Esc), &tx).await;
    app.poll_live(Instant::now());
    assert_eq!(count(&app, Role::Agent, "it is ten"), 1);
    assert_eq!(unread(&app, &channel), 0);
}

/// A background turn that ends reloads the conversation even under the
/// full-screen view. Focus moving away and back does not uncover it.
#[tokio::test]
async fn a_reload_behind_the_full_screen_view_is_read_when_it_closes() {
    let (mut app, channel) = after_one_turn();
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    app.poll_live(Instant::now());
    super::super::open_overlay(&mut app, "snapshot".into(), None);
    other_writer(&app, &channel, "agent", "it is ten");
    app.switch_channel(&channel).unwrap();
    assert_eq!(unread(&app, &channel), 1);
    handle_event(&mut app, Event::FocusLost, &tx).await;
    handle_event(&mut app, Event::FocusGained, &tx).await;
    assert_eq!(unread(&app, &channel), 1, "still covered");
    handle_event(&mut app, key(KeyCode::Esc), &tx).await;
    assert_eq!(unread(&app, &channel), 0);
}

#[tokio::test]
async fn a_reload_while_unfocused_is_read_once_focus_returns() {
    let (mut app, channel) = after_one_turn();
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    app.poll_live(Instant::now());
    handle_event(&mut app, Event::FocusLost, &tx).await;
    other_writer(&app, &channel, "agent", "it is ten");
    app.poll_live(Instant::now());
    app.switch_channel(&channel).unwrap();
    assert_eq!(count(&app, Role::Agent, "it is ten"), 1);
    assert_eq!(unread(&app, &channel), 1, "nobody was looking");
    handle_event(&mut app, Event::FocusGained, &tx).await;
    assert_eq!(unread(&app, &channel), 0);
}

#[test]
fn a_reload_in_front_of_the_user_is_read() {
    let (mut app, channel) = after_one_turn();
    app.poll_live(Instant::now());
    other_writer(&app, &channel, "agent", "it is ten");
    app.switch_channel(&channel).unwrap();
    assert_eq!(unread(&app, &channel), 0);
}

/// The retract line is in the log and history readers honour it, so the user
/// must not be told that the agent may still see the message.
#[test]
fn a_cancel_written_but_not_sealed_is_not_called_a_failure() {
    let (mut app, channel) = after_one_turn();
    app.begin_user_turn("never mind").expect("persisted");
    jam_head(&app, &channel);
    app.finish_partial();
    assert!(app.withdraw_cancelled_turn());
    app.retract_cancelled_turn();
    let said = |needle: &str| {
        app.messages
            .iter()
            .filter(|m| m.role == Role::System && m.text.contains(needle))
            .count()
    };
    assert_eq!(said("may still see"), 0);
    assert_eq!(said("could not be sealed"), 1);
    let history = super::super::persist::load(&app.home, &channel, &app.agent).unwrap();
    assert!(history.iter().all(|t| t.text != "never mind"));
}

/// A pane started with `--resume`, before its first frame, on a conversation
/// holding one message nobody has read. The first `App` owns the temp home:
/// keep it alive.
fn resumed_with_one_unread() -> (App, App, String) {
    let (mut app, channel) = after_one_turn();
    app.poll_live(Instant::now());
    // Read up to here, so only the next message counts.
    app.switch_channel(&channel).unwrap();
    other_writer(&app, &channel, "agent", "it is ten");
    let mut resumed =
        super::super::term::build_app(&app.home, &app.agent, true, app.theme).unwrap();
    resumed.render_mode = RenderMode::Inline;
    resumed.width = COLS;
    assert_eq!(count(&resumed, Role::Agent, "it is ten"), 1);
    (app, resumed, channel)
}

fn paint_once(app: &mut App, mut force_rebuild: bool) {
    let mut term = Terminal::with_options(
        TestBackend::new(COLS, ROWS),
        TerminalOptions {
            viewport: Viewport::Inline(VIEWPORT),
        },
    )
    .unwrap();
    super::super::events::paint_gated(&mut term, app, VIEWPORT, &mut force_rebuild).unwrap();
}

/// The real startup order: the first frame is painted before any event is
/// read, so nothing has said yet whether the terminal has focus.
#[tokio::test]
async fn a_resumed_conversation_is_unread_until_the_user_shows_up() {
    for sign in [
        key(KeyCode::Char('h')),
        Event::Paste("hi".into()),
        Event::FocusGained,
    ] {
        let (_home, mut app, channel) = resumed_with_one_unread();
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        paint_once(&mut app, false);
        assert_eq!(unread(&app, &channel), 1, "focus is only assumed");
        handle_event(&mut app, sign.clone(), &tx).await;
        paint_once(&mut app, false);
        assert_eq!(unread(&app, &channel), 0, "{sign:?}");
    }
}

/// A key typed while the first paint is still owed reads nothing yet.
#[tokio::test]
async fn a_key_before_the_first_frame_waits_for_that_frame() {
    let (_home, mut app, channel) = resumed_with_one_unread();
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    handle_event(&mut app, key(KeyCode::Char('h')), &tx).await;
    assert_eq!(unread(&app, &channel), 1, "nothing is on screen yet");
    paint_once(&mut app, true);
    assert_eq!(unread(&app, &channel), 1, "that paint was skipped");
    paint_once(&mut app, false);
    assert_eq!(unread(&app, &channel), 0);
}

/// Started in the background: a message that arrives there is unread too.
#[tokio::test]
async fn a_live_message_in_an_unattended_resume_stays_unread() {
    let (_home, mut app, channel) = resumed_with_one_unread();
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    paint_once(&mut app, false);
    other_writer(&app, &channel, "agent", "it is eleven");
    app.poll_live(Instant::now());
    assert_eq!(count(&app, Role::Agent, "it is eleven"), 1);
    paint_once(&mut app, false);
    assert_eq!(unread(&app, &channel), 2);
    handle_event(&mut app, Event::FocusGained, &tx).await;
    assert_eq!(unread(&app, &channel), 0);
}

#[tokio::test]
async fn a_conversation_resumed_unfocused_is_read_once_focus_returns() {
    let (_home, mut app, channel) = resumed_with_one_unread();
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    handle_event(&mut app, Event::FocusLost, &tx).await;
    paint_once(&mut app, false);
    assert_eq!(unread(&app, &channel), 1, "nobody was looking");
    handle_event(&mut app, Event::FocusGained, &tx).await;
    assert_eq!(unread(&app, &channel), 0);
}

/// Showing up reads what the resume loaded, not what arrived since.
#[tokio::test]
async fn a_message_landing_after_the_resume_loaded_stays_unread() {
    let (_home, mut app, channel) = resumed_with_one_unread();
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    other_writer(&app, &channel, "agent", "it is eleven");
    paint_once(&mut app, false);
    assert_eq!(unread(&app, &channel), 2);
    handle_event(&mut app, Event::FocusGained, &tx).await;
    paint_once(&mut app, false);
    assert_eq!(unread(&app, &channel), 1);
}
