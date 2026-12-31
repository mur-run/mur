//! #2712: `/bg`, Ctrl+B, `/new` and a channel switch move a running agent
//! turn to the background; its end and its approvals are routed by task id,
//! never into the conversation in front.

use super::super::app::{App, SlashCmd};
use super::super::notify::take_sent;
use super::super::slash_cmds::handle_slash;
use super::super::stream::{HitlRequest, StreamMsg};
use super::super::stream_handler::handle_stream;
use super::*;
use serde_json::json;

/// A fixture with a running turn in a real channel: the user line is
/// persisted (so `app.channel` is set), the agent is mid-reply.
fn running_turn() -> (App, String, String) {
    let mut app = App::test_fixture();
    let task = app.begin_user_turn("long job").expect("persisted");
    let channel = app.channel.as_ref().expect("channel").id.clone();
    (app, task, channel)
}

fn done(task_id: &str, reply: &str) -> StreamMsg {
    StreamMsg::Done {
        task_id: task_id.into(),
        task: Box::new(json!({
            "id": task_id,
            "state": "completed",
            "messages": [{"role": "agent", "parts": [{"kind": "text", "text": reply}]}],
        })),
    }
}

fn conversation(id: &str) -> ChannelMeta {
    ChannelMeta {
        id: id.into(),
        ordinal: 1,
        handle: id.into(),
    }
}

fn agent_lines(app: &App, channel: &str) -> Vec<String> {
    super::super::persist::load(&app.home, channel, &app.agent)
        .unwrap()
        .into_iter()
        .filter(|t| t.role == "agent")
        .map(|t| t.text)
        .collect()
}

#[tokio::test]
async fn bg_moves_the_turn_and_opens_a_fresh_conversation() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, channel) = running_turn();
    handle_slash(&mut app, SlashCmd::Bg, &tx).await;
    assert!(!app.streaming && app.current_task_id.is_none());
    assert!(app.bg_turns.contains(&task));
    assert!(
        app.channel.is_none(),
        "a new, empty conversation is in front"
    );
    assert!(
        app.messages
            .iter()
            .any(|m| m.text.contains("moved to the background"))
    );
    assert!(app.bg_turns.in_channel(&channel));
}

#[tokio::test]
async fn bg_with_nothing_running_is_only_a_hint() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    handle_slash(&mut app, SlashCmd::Bg, &tx).await;
    assert!(app.bg_turns.len() == 0);
    assert!(
        app.messages
            .last()
            .unwrap()
            .text
            .contains("nothing running")
    );
}

#[tokio::test]
async fn bg_takes_the_bang_command_before_the_turn() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, _) = running_turn();
    let (c, _r) = tokio::sync::oneshot::channel();
    app.shell
        .begin(super::super::shell::OwnedPid::unowned(0), c)
        .unwrap();
    app.begin_shell("sleep 9");
    handle_slash(&mut app, SlashCmd::Bg, &tx).await;
    assert_eq!(app.jobs.len(), 1, "first press: the command");
    assert!(app.bg_turns.len() == 0 && app.streaming);
    handle_slash(&mut app, SlashCmd::Bg, &tx).await;
    assert!(app.bg_turns.contains(&task), "second press: the turn");
}

#[tokio::test]
async fn new_leaves_the_turn_running() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, _) = running_turn();
    handle_slash(&mut app, SlashCmd::Clear, &tx).await;
    assert!(
        app.bg_turns.contains(&task),
        "/new backgrounds, never cancels"
    );
    assert!(
        app.messages
            .iter()
            .any(|m| m.text.contains("keeps running in the background"))
    );
}

#[tokio::test]
async fn runtime_accepted_turn_is_not_written_twice() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, channel) = running_turn();
    detach_turn(&mut app, &tx).unwrap();
    handle_stream(
        &mut app,
        StreamMsg::BgResult {
            task_id: task.clone(),
            result: Ok(true),
        },
        &tx,
    );
    handle_stream(&mut app, done(&task, "all done"), &tx);
    assert!(app.bg_turns.len() == 0);
    assert!(
        agent_lines(&app, &channel).is_empty(),
        "the runtime writes it, not murmur"
    );
    assert!(app.messages.iter().any(|m| m.text.contains("finished")));
}

#[tokio::test]
async fn refused_turn_is_written_by_murmur_even_if_it_ended_first() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, channel) = running_turn();
    detach_turn(&mut app, &tx).unwrap();
    // The stream ends before `turn/background` answers…
    handle_stream(&mut app, done(&task, "all done"), &tx);
    assert!(
        app.bg_turns.contains(&task),
        "held until we know who writes"
    );
    // …and the runtime refuses: the turn had already settled.
    handle_stream(
        &mut app,
        StreamMsg::BgResult {
            task_id: task.clone(),
            result: Err("task already completed".into()),
        },
        &tx,
    );
    assert_eq!(agent_lines(&app, &channel), vec!["all done".to_string()]);
}

/// #2748 review: `turn/background` succeeded but its answer was lost, so
/// murmur takes the write while the runtime also writes. Both use the
/// runtime's reply key: the channel keeps one reply, not two.
#[tokio::test]
async fn a_lost_answer_does_not_write_the_reply_twice() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, channel) = running_turn();
    detach_turn(&mut app, &tx).unwrap();
    // The runtime took the turn and wrote its reply under its key…
    super::super::persist::Session::open_existing(&app.home, &app.agent, &channel)
        .and_then(|mut s| {
            s.append_keyed(
                "agent",
                "all done",
                super::super::persist::AppendExtras {
                    task_id: Some(&task),
                    idem: Some(mur_common::channel::background_reply_idempotency_key(&task)),
                    ..Default::default()
                },
            )
        })
        .unwrap();
    handle_stream(&mut app, done(&task, "all done"), &tx);
    // …but murmur only saw the dial fail.
    handle_stream(
        &mut app,
        StreamMsg::BgResult {
            task_id: task.clone(),
            result: Err("connection reset".into()),
        },
        &tx,
    );
    assert_eq!(agent_lines(&app, &channel), vec!["all done".to_string()]);
}

fn ended(task_id: &str, state: &str, message: &str) -> StreamMsg {
    StreamMsg::Done {
        task_id: task_id.into(),
        task: Box::new(json!({
            "id": task_id,
            "state": state,
            "error": {"message": message},
        })),
    }
}

/// The agent lines' `background` stamps, oldest first.
fn stamps(app: &App, channel: &str) -> Vec<Option<String>> {
    mur_channel::ChannelService::open(&app.home)
        .unwrap()
        .load_events(channel)
        .unwrap()
        .into_iter()
        .filter(|e| matches!(e.actor, mur_common::channel::ChannelActor::Agent { .. }))
        .map(|e| mur_common::channel::BackgroundEnd::from_payload(&e.payload))
        .map(|b| b.map(|b| b.as_str().to_string()))
        .collect()
}

/// #2748 review: when murmur writes a backgrounded turn's end in the
/// runtime's stead, it writes what the runtime would have — the same
/// marker and the same `background` stamp — so whichever lands first under
/// the shared key reads the same, and the next turn confirms it.
#[tokio::test]
async fn murmur_writes_a_failed_or_cancelled_end_as_the_runtime_does() {
    use mur_common::channel::{cancelled_turn_marker, failed_turn_marker};
    for (state, marker, stamp) in [
        ("failed", failed_turn_marker("provider 500"), "failed"),
        ("cancelled", cancelled_turn_marker(), "stopped"),
    ] {
        let (tx, _rx) = mpsc::channel(16);
        let (mut app, task, channel) = running_turn();
        detach_turn(&mut app, &tx).unwrap();
        handle_stream(&mut app, ended(&task, state, "provider 500"), &tx);
        let refused = StreamMsg::BgResult {
            task_id: task.clone(),
            result: Err("connection reset".into()),
        };
        handle_stream(&mut app, refused, &tx);
        assert_eq!(agent_lines(&app, &channel), vec![marker], "{state}");
        assert_eq!(
            stamps(&app, &channel),
            vec![Some(stamp.to_string())],
            "{state}"
        );
    }
}

#[tokio::test]
async fn murmur_stamps_a_completed_background_reply_done() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, channel) = running_turn();
    detach_turn(&mut app, &tx).unwrap();
    handle_stream(&mut app, done(&task, "all done"), &tx);
    let refused = StreamMsg::BgResult {
        task_id: task.clone(),
        result: Err("task already completed".into()),
    };
    handle_stream(&mut app, refused, &tx);
    assert_eq!(stamps(&app, &channel), vec![Some("done".to_string())]);
}

#[tokio::test]
async fn a_background_approval_never_takes_the_front_modal() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, _) = running_turn();
    detach_turn(&mut app, &tx).unwrap();
    let req = super::super::stream::HitlRequest::from_params(json!({
        "hitl_id": "h-1",
        "tool_name": "bash",
        "tool_input": {"command": "rm -rf build"},
        "timeout_ms": 1000,
    }))
    .remove(0);
    handle_stream(&mut app, StreamMsg::Hitl { task_id: task, req }, &tx);
    assert!(app.hitl.is_none());
    assert!(app.messages.last().unwrap().text.contains(WAITING_MARKER));
}

#[test]
fn a_parked_call_marks_its_channel_waiting() {
    let app = App::test_fixture_unpersisted();
    let parked = Parked::from_value(&json!({"pending": [
        {"hitl_id": "h", "task_id": "t", "tool_name": "bash", "label": "bash: ls", "channel_id": "c1"},
        {"hitl_id": "s", "task_id": "-", "tool_name": "ssh_sign", "label": "ssh"},
    ]}));
    assert_eq!(marker_for(&app, &parked, "c1"), Some(WAITING_MARKER));
    assert_eq!(marker_for(&app, &parked, "c2"), None);
}

#[test]
fn status_note_counts_background_turns() {
    let mut app = App::test_fixture_unpersisted();
    assert_eq!(status_note(&app), None);
    app.bg_turns.insert(BgTurn {
        task_id: "t".into(),
        channel: conversation("c"),
        started: Instant::now(),
        owner: Owner::Runtime,
        ended: None,
        reply_to_seq: None,
    });
    assert!(status_note(&app).unwrap().starts_with("1 bg turn · "));
}

/// A turn already in the background, as `detach_turn` leaves it.
fn seed(app: &mut App, n: usize) {
    for i in 0..n {
        app.bg_turns.insert(BgTurn {
            task_id: format!("seed-{i}"),
            channel: conversation(&format!("c-{i}")),
            started: Instant::now(),
            owner: Owner::Runtime,
            ended: None,
            reply_to_seq: None,
        });
    }
}

#[tokio::test]
async fn a_full_background_refuses_and_keeps_the_turn_in_front() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, channel) = running_turn();
    seed(&mut app, MAX_BG_TURNS);
    handle_slash(&mut app, SlashCmd::Bg, &tx).await;
    assert!(app.streaming && app.current_task_id.as_deref() == Some(task.as_str()));
    assert_eq!(app.bg_turns.len(), MAX_BG_TURNS);
    assert!(
        app.messages
            .last()
            .unwrap()
            .text
            .contains("already in the background")
    );
    // `/new` must not fall back to cancelling the turn either.
    handle_slash(&mut app, SlashCmd::Clear, &tx).await;
    assert!(app.streaming, "/new refused, the turn still runs in front");
    assert_eq!(app.channel.as_ref().map(|c| c.id.clone()), Some(channel));
}

#[tokio::test]
async fn jobs_lists_background_turns_beside_bang_jobs() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, channel) = running_turn();
    detach_turn(&mut app, &tx).unwrap();
    let parked = Parked::default();
    let lines = list_lines(&app, &parked, Instant::now());
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("running"), "{lines:?}");
    // A parked approval in its channel makes it `blocked`.
    let parked = Parked::from_value(&json!({"pending": [
        {"hitl_id": "h", "task_id": task, "tool_name": "bash", "channel_id": channel},
    ]}));
    assert!(list_lines(&app, &parked, Instant::now())[0].contains("blocked"));
    let text = super::super::jobs_cmd::list_text_with(&app, &lines, Instant::now());
    assert!(!text.contains("no background jobs"), "{text}");
}

#[tokio::test]
async fn an_unseen_end_stays_in_jobs_until_its_channel_is_opened() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, channel) = running_turn();
    handle_slash(&mut app, SlashCmd::Bg, &tx).await;
    on_bg_result(&mut app, &task, Ok(true));
    handle_stream(
        &mut app,
        StreamMsg::TurnLost {
            task_id: task.clone(),
            note: "stream dropped".into(),
            resend: None,
        },
        &tx,
    );
    let lines = list_lines(&app, &Parked::default(), Instant::now());
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("abandoned"),
        "a lost stream is `abandoned`, not `stopped`: {lines:?}"
    );
    app.bg_turns.forget_ended(&channel);
    assert!(list_lines(&app, &Parked::default(), Instant::now()).is_empty());
}

/// #2748 review: `/jobs` says how a turn ended in the word its channel
/// stamp uses — a cancelled turn is `stopped`, never `failed`.
#[tokio::test]
async fn jobs_names_an_ended_turn_as_its_channel_stamp_does() {
    for (state, word) in [("cancelled", "stopped"), ("failed", "failed")] {
        let (tx, _rx) = mpsc::channel(16);
        let (mut app, task, _channel) = running_turn();
        handle_slash(&mut app, SlashCmd::Bg, &tx).await;
        on_bg_result(&mut app, &task, Ok(true));
        handle_stream(&mut app, ended(&task, state, "provider 500"), &tx);
        let lines = list_lines(&app, &Parked::default(), Instant::now());
        assert_eq!(lines.len(), 1, "{state}: {lines:?}");
        assert!(lines[0].contains(word), "{state}: {lines:?}");
    }
}

/// Version skew (#2712): a runtime from before it wrote background replies
/// answers `turn/background` without `writes_reply`. murmur must keep the
/// write, or the reply is lost.
#[test]
fn an_answer_without_writes_reply_means_the_runtime_does_not() {
    assert!(!runtime_writes_reply(
        &json!({"task_id": "t", "background": true})
    ));
    assert!(!runtime_writes_reply(&json!({"writes_reply": false})));
    assert!(runtime_writes_reply(&json!({"writes_reply": true})));
}

#[tokio::test]
async fn an_older_runtime_leaves_the_reply_to_murmur() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, channel) = running_turn();
    detach_turn(&mut app, &tx).unwrap();
    handle_stream(
        &mut app,
        StreamMsg::BgResult {
            task_id: task.clone(),
            result: Ok(false),
        },
        &tx,
    );
    assert!(
        app.messages
            .iter()
            .any(|m| m.text.contains("will not save this background reply")),
        "the user is told to keep murmur open"
    );
    assert_eq!(app.bg_turns.held_here(), 1, "quit is gated on it");
    handle_stream(&mut app, done(&task, "all done"), &tx);
    assert_eq!(agent_lines(&app, &channel), vec!["all done".to_string()]);
}

#[tokio::test]
async fn quit_asks_twice_while_murmur_still_holds_a_reply() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, _) = running_turn();
    detach_turn(&mut app, &tx).unwrap();
    on_bg_result(&mut app, &task, Ok(false));
    assert!(super::super::jobs_cmd::quit_needs_confirm(&mut app));
    assert!(
        app.messages
            .last()
            .unwrap()
            .text
            .contains("quit loses its reply")
    );
    assert!(!super::super::jobs_cmd::quit_needs_confirm(&mut app));
    // Once the runtime owns the reply, quitting loses nothing.
    let (mut app, task, _) = running_turn();
    detach_turn(&mut app, &tx).unwrap();
    on_bg_result(&mut app, &task, Ok(true));
    assert!(!super::super::jobs_cmd::quit_needs_confirm(&mut app));
}

/// #2748 review: `/channels` with a name that resolves to nothing changes
/// nothing — the turn stays running in front, not moved to the background.
#[tokio::test]
async fn a_switch_to_an_unknown_channel_keeps_the_turn_in_front() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, _channel) = running_turn();
    let cmd = super::super::app::parse_slash("/channels 99").expect("parses");
    assert!(matches!(
        cmd,
        SlashCmd::Channels {
            target: Some(_),
            ..
        }
    ));
    handle_slash(&mut app, cmd, &tx).await;
    assert!(app.streaming, "still running in front");
    assert!(!app.bg_turns.contains(&task), "not moved to the background");
    assert_eq!(app.current_task_id.as_deref(), Some(task.as_str()));
}

/// #2748 re-review: a target that resolved but cannot be opened changes
/// nothing either — the turn is not moved or cancelled before the switch is
/// known to succeed. The log turning unreadable between the listing and the
/// switch is staged by calling the switch with the resolved id directly: the
/// listing reads the same log, so a log broken beforehand never resolves.
#[tokio::test]
async fn a_switch_to_an_unopenable_channel_keeps_the_turn_in_front() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, channel) = running_turn();
    let mut other = super::super::persist::Session::create(&app.home, &app.agent).unwrap();
    other.append("user", "elsewhere", None, &[]).unwrap();
    let other_id = other.channel_id().expect("created").to_string();
    // Resolved a moment ago; unreadable now: a directory where the log is.
    let log = mur_channel::ChannelStore::new(&app.home)
        .events_path(&other_id)
        .unwrap();
    std::fs::remove_file(&log).unwrap();
    std::fs::create_dir(&log).unwrap();
    super::super::slash_cmds::channel_switch::switch(&mut app, &tx, &other_id, "#2").await;
    assert!(
        app.messages
            .iter()
            .any(|m| m.text.contains("could not switch")),
        "the failure is reported: {:?}",
        app.messages.iter().map(|m| &m.text).collect::<Vec<_>>()
    );
    assert!(app.streaming, "still running in front");
    assert!(!app.bg_turns.contains(&task), "not moved to the background");
    assert_eq!(app.current_task_id.as_deref(), Some(task.as_str()));
    assert_eq!(
        app.channel.as_ref().map(|c| c.id.as_str()),
        Some(channel.as_str())
    );
}

fn said(app: &App, needle: &str) -> bool {
    app.messages.iter().any(|m| m.text.contains(needle))
}

/// #2748 review: a background reply that lands in the open channel while a
/// turn runs in front is not pointed at with `/channels`, and is on screen
/// once the front turn ends.
#[tokio::test]
async fn a_background_reply_in_the_open_channel_shows_after_the_front_turn() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, channel) = running_turn();
    detach_turn(&mut app, &tx).unwrap();
    // Back in the same channel, with a new turn running in front.
    app.switch_channel(&channel).unwrap();
    let front = app.begin_user_turn("meanwhile").expect("persisted");
    assert!(app.streaming);
    let ok = StreamMsg::BgResult {
        task_id: task.clone(),
        result: Ok(false),
    };
    handle_stream(&mut app, ok, &tx);
    handle_stream(&mut app, done(&task, "all done"), &tx);
    assert!(!said(&app, "/channels"), "the channel is already open");
    assert!(!app.messages.iter().any(|m| m.text == "all done"));
    handle_stream(&mut app, done(&front, "front reply"), &tx);
    assert!(!app.streaming);
    assert!(
        app.messages.iter().any(|m| m.text == "all done"),
        "the background reply is shown once the front turn ends"
    );
}

/// #2748 review: a `turn/background` that failed outright leaves the write
/// to murmur, and says so.
#[tokio::test]
async fn a_failed_move_says_murmur_must_stay_open() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, _channel) = running_turn();
    detach_turn(&mut app, &tx).unwrap();
    let failed = StreamMsg::BgResult {
        task_id: task.clone(),
        result: Err("connection reset".into()),
    };
    handle_stream(&mut app, failed, &tx);
    assert!(said(&app, "connection reset") && said(&app, "keep murmur open"));
}

/// #2748 review: the move failed (murmur owns the write) and then the stream
/// was lost. The turn may still be running on the runtime, which did take it:
/// murmur's note must not take the reply's key, or the real reply that lands
/// later is dropped as a duplicate.
#[tokio::test]
async fn a_lost_stream_never_shadows_the_reply_the_runtime_writes_later() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, channel) = running_turn();
    detach_turn(&mut app, &tx).unwrap();
    let failed = StreamMsg::BgResult {
        task_id: task.clone(),
        result: Err("connection reset".into()),
    };
    handle_stream(&mut app, failed, &tx);
    let lost = StreamMsg::TurnLost {
        task_id: task.clone(),
        note: "stream dropped".into(),
        resend: None,
    };
    handle_stream(&mut app, lost, &tx);
    // …the runtime finishes the turn after all and writes its reply.
    super::super::persist::Session::open_existing(&app.home, &app.agent, &channel)
        .and_then(|mut s| {
            s.append_keyed(
                "agent",
                "all done",
                super::super::persist::AppendExtras {
                    task_id: Some(&task),
                    idem: Some(mur_common::channel::background_reply_idempotency_key(&task)),
                    ..Default::default()
                },
            )
        })
        .unwrap();
    let lines = agent_lines(&app, &channel);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].contains("stream lost"), "{lines:?}");
    assert_eq!(lines[1], "all done");
}

/// A dial error on a background turn's stream is a lost stream too: the
/// turn's end is unknown, so it is not written under the reply's key.
#[tokio::test]
async fn a_stream_error_on_a_background_turn_is_a_lost_stream() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, channel) = running_turn();
    detach_turn(&mut app, &tx).unwrap();
    on_bg_result(&mut app, &task, Err("connection reset".into()));
    let err = StreamMsg::Err {
        task_id: task.clone(),
        error: "broken pipe".into(),
    };
    handle_stream(&mut app, err, &tx);
    let stamps = stamps(&app, &channel);
    assert_eq!(stamps, vec![Some("abandoned".to_string())]);
    let lines = agent_lines(&app, &channel);
    assert!(lines[0].contains("broken pipe"), "{lines:?}");
}

/// The read position the index holds for `channel`.
fn last_read(app: &App, channel: &str) -> i64 {
    mur_channel::ChannelService::open(&app.home)
        .unwrap()
        .list(1000)
        .unwrap()
        .into_iter()
        .find(|r| r.id == channel)
        .expect("indexed")
        .last_read_seq
}

/// #2712 review: a background reply appended to the target after the switch
/// loaded it — but before the switch marked it read — was never on screen,
/// so it must stay unread rather than be swallowed by the read mark.
#[tokio::test]
async fn a_reply_landing_mid_switch_stays_unread() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    let mut other = super::super::persist::Session::create(&app.home, &app.agent).unwrap();
    let shown = other.append("user", "elsewhere", None, &[]).unwrap();
    let other_id = other.channel_id().expect("created").to_string();
    let prepared = app.prepare_channel(&other_id).unwrap();
    // The race: the runtime writes a background reply right after the load.
    let late = other
        .append_keyed("agent", "late reply", Default::default())
        .unwrap();
    assert!(late > shown);
    super::super::slash_cmds::channel_switch::switch_prepared(
        &mut app, &tx, prepared, &other_id, "#2",
    )
    .await;
    assert_eq!(
        last_read(&app, &other_id),
        i64::try_from(shown).unwrap(),
        "read only up to what the switch loaded"
    );
    assert!(
        !app.messages.iter().any(|m| m.text.contains("late reply")),
        "the late reply was not on screen"
    );
}

/// Another conversation is in front by then: its number would send the user
/// to the wrong place.
#[tokio::test]
async fn background_notifications_name_the_conversation_they_are_about() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, _) = running_turn();
    let number = app.channel.as_ref().unwrap().ordinal;
    assert!(number > 0);
    handle_slash(&mut app, SlashCmd::Bg, &tx).await;
    app.focused = false;
    let req = HitlRequest::from_params(json!({
        "hitl_id": "h-1", "tool_name": "bash",
        "tool_input": {"command": "sudo make install"}, "timeout_ms": 60_000,
    }))
    .remove(0);
    let task_id = task.clone();
    handle_stream(&mut app, StreamMsg::Hitl { task_id, req }, &tx);
    handle_stream(&mut app, done(&task, "ok"), &tx);
    on_bg_result(&mut app, &task, Ok(true));
    let title = format!("a#{number}");
    assert_eq!(
        take_sent(),
        [
            (
                title.clone(),
                "Approval needed: bash [privileged: sudo]: sudo make install".to_string()
            ),
            (title, "Background turn finished".to_string()),
        ]
    );
}
