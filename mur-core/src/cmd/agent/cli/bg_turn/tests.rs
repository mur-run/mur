use super::*;
use serde_json::json;

fn turn(task: &str, channel: &str, state: BgState) -> BgTurn {
    BgTurn {
        task_id: task.into(),
        channel_id: channel.into(),
        handle: "7".into(),
        started: Instant::now(),
        state,
        note: None,
    }
}

/// An app mid-turn on a saved channel, with one turn in flight.
fn mid_turn() -> (App, String) {
    let mut app = App::test_fixture();
    let task = app.begin_user_turn("do the thing").expect("persisted");
    assert!(app.channel.is_some(), "first append creates the channel");
    (app, task)
}

fn hitl(id: &str) -> StreamMsg {
    let req = stream::HitlRequest::from_params(json!({
        "hitl_id": id, "tool_name": "bash",
        "tool_input": {"command": "rm x"}, "timeout_ms": 1000
    }))
    .remove(0);
    StreamMsg::Hitl {
        task_id: String::new(),
        req,
    }
}

#[tokio::test]
async fn bg_moves_the_turn_and_opens_a_new_conversation() {
    let (mut app, task) = mid_turn();
    let old = app.channel.clone().unwrap().id;
    let (tx, _rx) = mpsc::channel(16);
    background(&mut app, &tx);
    assert!(!app.streaming);
    assert!(app.current_task_id.is_none());
    assert_eq!(app.bg_turns.iter().count(), 1);
    let t = app.bg_turns.iter().next().unwrap();
    assert_eq!(
        (t.task_id.as_str(), t.channel_id.as_str()),
        (task.as_str(), old.as_str())
    );
    assert_ne!(app.channel.as_ref().map(|c| c.id.clone()), Some(old));
}

#[tokio::test]
async fn bg_with_nothing_running_is_a_hint_only() {
    let mut app = App::test_fixture();
    let (tx, _rx) = mpsc::channel(16);
    background(&mut app, &tx);
    assert!(app.bg_turns.is_empty());
    assert!(
        app.messages
            .last()
            .unwrap()
            .text
            .contains("nothing is running")
    );
}

#[tokio::test]
async fn unsaved_conversation_is_not_backgrounded() {
    let mut app = App::test_fixture();
    app.begin_turn(); // a turn with no persisted channel behind it
    let (tx, _rx) = mpsc::channel(16);
    background(&mut app, &tx);
    assert!(app.bg_turns.is_empty());
    assert!(app.streaming, "left in the foreground");
    assert!(app.messages.last().unwrap().text.contains("not saved yet"));
}

#[tokio::test]
async fn done_writes_the_reply_into_the_turns_own_channel() {
    let (mut app, task) = mid_turn();
    let old = app.channel.clone().unwrap().id;
    let (tx, _rx) = mpsc::channel(16);
    background(&mut app, &tx);
    let task_value = json!({"state": "completed", "id": task,
        "messages": [{"role": "agent", "parts": [{"kind": "text", "text": "all done"}]}]});
    let back = route(
        &mut app,
        StreamMsg::Done {
            task_id: task.clone(),
            task: Box::new(task_value),
        },
    );
    assert!(back.is_none(), "consumed, not handed to the foreground");
    assert_eq!(app.bg_turns.iter().next().unwrap().state, BgState::Done);
    let turns = super::super::persist::load(&app.home, &old, &app.agent).unwrap();
    assert!(
        turns
            .iter()
            .any(|t| t.role == "agent" && t.text == "all done"),
        "{turns:?}"
    );
    // The foreground conversation is untouched.
    assert!(!app.messages.iter().any(|m| m.text == "all done"));
}

#[tokio::test]
async fn approval_marks_blocked_and_output_unblocks() {
    let (mut app, task) = mid_turn();
    let (tx, _rx) = mpsc::channel(16);
    background(&mut app, &tx);
    let StreamMsg::Hitl { req, .. } = hitl("h1") else {
        unreachable!()
    };
    assert!(
        route(
            &mut app,
            StreamMsg::Hitl {
                task_id: task.clone(),
                req
            }
        )
        .is_none()
    );
    assert_eq!(app.bg_turns.iter().next().unwrap().state, BgState::Blocked);
    assert!(app.hitl.is_none(), "never opens the foreground modal");
    assert!(
        app.messages
            .last()
            .unwrap()
            .text
            .contains("mur agent hitl a approve h1")
    );
    route(
        &mut app,
        StreamMsg::Delta {
            task_id: task,
            text: "x".into(),
            thinking: false,
        },
    );
    assert_eq!(app.bg_turns.iter().next().unwrap().state, BgState::Running);
}

#[tokio::test]
async fn failure_and_lost_runtime_have_their_own_states() {
    let (mut app, task) = mid_turn();
    let (tx, _rx) = mpsc::channel(16);
    background(&mut app, &tx);
    route(
        &mut app,
        StreamMsg::TurnLost {
            task_id: task,
            note: "agent restarted".into(),
            resend: None,
        },
    );
    let t = app.bg_turns.iter().next().unwrap();
    assert_eq!(t.state, BgState::Stopped);
    assert_eq!(t.note.as_deref(), Some("agent restarted"));
}

#[test]
fn other_events_fall_through_to_the_foreground() {
    let mut app = App::test_fixture();
    let m = StreamMsg::Delta {
        task_id: "fg".into(),
        text: "hi".into(),
        thinking: false,
    };
    assert!(route(&mut app, m).is_some());
    assert!(route(&mut app, StreamMsg::Note("n".into())).is_some());
}

#[test]
fn marker_prefers_blocked_and_mark_read_keeps_live_turns() {
    let mut b = BgTurns::default();
    b.turns.push(turn("a", "c1", BgState::Running));
    b.turns.push(turn("b", "c1", BgState::Blocked));
    b.turns.push(turn("c", "c2", BgState::Done));
    assert_eq!(b.marker("c1"), Some("🔔"));
    assert_eq!(b.marker("c2"), Some("✓"));
    assert_eq!(b.marker("zz"), None);
    b.mark_read("c1");
    assert_eq!(b.iter().count(), 3, "live turns stay");
    b.mark_read("c2");
    assert_eq!(b.marker("c2"), None, "a done turn is gone once read");
}

#[test]
fn channels_listing_gets_markers_only_on_matching_rows() {
    let mut b = BgTurns::default();
    b.turns.push(turn("a", "idA", BgState::Blocked));
    let si = |id: &str, h: &str| super::super::persist::SessionInfo {
        id: id.into(),
        preview: "p".into(),
        turns: 2,
        ordinal: 5,
        handle: h.into(),
    };
    let rows = [si("idA", "aaaa"), si("idB", "bbbb")];
    let text = "channels:\n  5 · aaaa · 2 turns · p\n  5 · bbbb · 2 turns · p".to_string();
    let out = mark_rows(&b, &rows, text.clone());
    assert!(out.contains("🔔 5 · aaaa"), "{out}");
    assert!(out.contains("\n  5 · bbbb"), "{out}");
    assert_eq!(mark_rows(&BgTurns::default(), &rows, text.clone()), text);
}

/// The double Ctrl+C quit used to set `should_quit` directly and skip the
/// background cancel; it now goes through `finish_quit` like Ctrl+D.
#[tokio::test]
async fn double_ctrl_c_quit_cancels_background_turns() {
    let mut app = App::test_fixture();
    app.bg_turns
        .turns
        .push(turn("BG-1", "c1", BgState::Running));
    let (tx, mut rx) = mpsc::channel(8);

    crate::cmd::agent::cli::hitl::handle_ctrl_c(&mut app, &tx);
    assert!(!app.should_quit, "first press only arms");
    crate::cmd::agent::cli::hitl::handle_ctrl_c(&mut app, &tx);

    assert!(app.should_quit);
    let msg = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
        .await
        .expect("cancel attempted in time");
    assert!(
        matches!(&msg, Some(StreamMsg::Note(n)) if n.starts_with("cancel failed")),
        "got {msg:?}"
    );
}

#[tokio::test]
async fn drain_cancels_waits_for_spawned_cancels() {
    let mut app = App::test_fixture();
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let f2 = flag.clone();
    app.track_cancel(tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        f2.store(true, std::sync::atomic::Ordering::SeqCst);
    }));
    assert!(super::super::hitl::drain_cancels(&mut app, std::time::Duration::from_secs(2)).await);
    assert!(flag.load(std::sync::atomic::Ordering::SeqCst));
    assert!(app.cancels.is_empty());
}

#[tokio::test]
async fn drain_cancels_gives_up_after_timeout() {
    let mut app = App::test_fixture();
    app.track_cancel(tokio::spawn(std::future::pending::<()>()));
    assert!(
        !super::super::hitl::drain_cancels(&mut app, std::time::Duration::from_millis(20)).await
    );
}

/// Review of #2746: with the background full, `/new` used to fall into the
/// cancel branch and silently drop a saved conversation's running turn.
#[tokio::test]
async fn park_refuses_when_background_is_full_and_keeps_the_turn() {
    let (mut app, task) = mid_turn();
    for i in 0..MAX_BG_TURNS {
        app.bg_turns
            .turns
            .push(turn(&format!("BG-{i}"), "c1", BgState::Running));
    }
    let (tx, _rx) = mpsc::channel(16);
    assert!(!park_or_cancel(&mut app, &tx), "caller must not switch");
    assert!(app.streaming, "turn stays in the foreground");
    assert_eq!(app.current_task_id.as_deref(), Some(task.as_str()));
    assert!(app.cancels.is_empty(), "no cancel was sent");
    assert_eq!(app.bg_turns.live(), MAX_BG_TURNS);
    assert!(
        app.messages
            .last()
            .unwrap()
            .text
            .contains("already in the background")
    );
}

#[tokio::test]
async fn park_still_cancels_an_unsaved_turn_and_lets_the_caller_go_on() {
    let mut app = App::test_fixture();
    app.begin_turn();
    let (tx, _rx) = mpsc::channel(16);
    assert!(park_or_cancel(&mut app, &tx));
    assert!(!app.streaming);
    assert_eq!(app.cancels.len(), 1, "the unsaved turn was cancelled");
}

#[tokio::test]
async fn park_moves_a_saved_turn_and_lets_the_caller_go_on() {
    let (mut app, _task) = mid_turn();
    let (tx, _rx) = mpsc::channel(16);
    assert!(park_or_cancel(&mut app, &tx));
    assert_eq!(app.bg_turns.live(), 1);
    assert!(app.cancels.is_empty());
}

/// Review of #2746: an `event_loop` error skipped `finish_quit`, so the
/// drain afterwards had nothing to wait for and background turns ran on.
#[tokio::test]
async fn teardown_after_a_loop_error_cancels_background_turns() {
    let mut app = App::test_fixture();
    app.bg_turns
        .turns
        .push(turn("BG-1", "c1", BgState::Running));
    assert!(!app.should_quit, "loop died without a quit");
    super::super::hitl::ensure_quit_teardown(&mut app);
    assert!(app.should_quit);
    assert_eq!(app.cancels.len(), 1, "a cancel is in flight for the drain");
}

#[tokio::test]
async fn teardown_after_a_normal_quit_does_not_cancel_twice() {
    let mut app = App::test_fixture();
    app.bg_turns
        .turns
        .push(turn("BG-1", "c1", BgState::Running));
    app.should_quit = true; // finish_quit already ran
    super::super::hitl::ensure_quit_teardown(&mut app);
    assert!(app.cancels.is_empty());
}
