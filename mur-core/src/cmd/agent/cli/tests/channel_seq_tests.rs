//! at-mention C1: murmur names the user event a turn answers
//! (`context.channel_id` + `context.channel_seq`) and refuses the turn when
//! that event could not be written.

use super::super::*;
use mur_common::channel::{ChannelActor, EventKind};

/// An app on a home that outlives the test body (the plain fixture drops its
/// tempdir), with a signing identity for agent `a` planted.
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

/// Every `Human` event's seq in the pane's channel, oldest first.
fn human_seqs(app: &App) -> Vec<u64> {
    let id = app.channel.as_ref().expect("channel created").id.clone();
    mur_channel::ChannelService::open(&app.home)
        .unwrap()
        .load_events(&id)
        .unwrap()
        .iter()
        .filter(|e| matches!(e.actor, ChannelActor::Human { .. }) && e.kind == EventKind::Message)
        .map(|e| e.seq)
        .collect()
}

/// Make every later append to the pane's channel fail: a manifest from a
/// newer build refuses the append under the lock (A3 gate).
fn break_channel(app: &App) {
    let id = app.channel.as_ref().expect("channel created").id.clone();
    let manifest = app.home.join("channels").join(&id).join("channel.yaml");
    std::fs::write(manifest, "v: 999\n").unwrap();
}

#[tokio::test]
async fn a_typed_turn_sends_the_channel_id_and_the_user_events_seq() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    start_turn(&mut app, "hello".into(), TurnOrigin::Keystroke, &tx);
    let params = app.inflight_params.clone().expect("turn started");
    let seqs = human_seqs(&app);
    assert_eq!(seqs.len(), 1);
    let id = app.channel.as_ref().unwrap().id.clone();
    assert_eq!(params["context"]["channel_id"], id.as_str());
    assert_eq!(params["context"]["channel_seq"], seqs[0]);
    assert_eq!(app.pending_channel, Some((id, seqs[0])));
}

#[tokio::test]
async fn a_failed_append_refuses_the_turn() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    start_turn(&mut app, "first".into(), TurnOrigin::Keystroke, &tx);
    app.streaming = false;
    app.current_task_id = None;
    app.inflight_params = None;
    break_channel(&app);
    let before = app.messages.len();

    start_turn(&mut app, "second".into(), TurnOrigin::Keystroke, &tx);

    assert!(!app.streaming, "no turn started");
    assert!(app.inflight_params.is_none(), "nothing dialed");
    assert!(
        !app.messages.iter().any(|m| m.text == "second"),
        "the unsaved user bubble is withdrawn"
    );
    assert!(
        app.messages.iter().any(|m| m
            .text
            .contains("message not saved to the channel; not sent")),
        "{:?}",
        app.messages.iter().map(|m| &m.text).collect::<Vec<_>>()
    );
    assert!(app.messages.len() > before, "the refusal is shown");
}

/// `retry_send` replays the params untouched, so the replay still names the
/// same user event — it is the same turn, not a new one.
#[tokio::test]
async fn a_replayed_send_keeps_the_channel_seq() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    start_turn(&mut app, "hello".into(), TurnOrigin::Keystroke, &tx);
    let first = app.inflight_params.clone().unwrap();
    slash_cmds::retry_send(&mut app, first.clone(), &tx);
    let replay = app.inflight_params.clone().unwrap();
    assert_ne!(replay["task_id"], first["task_id"]);
    assert_eq!(
        replay["context"]["channel_seq"],
        first["context"]["channel_seq"]
    );
    assert_eq!(
        replay["context"]["channel_id"],
        first["context"]["channel_id"]
    );
}

/// A lost turn is re-sent as a new user turn: a second Human event, and the
/// in-flight params name the second one.
#[tokio::test]
async fn a_lost_turn_resend_names_the_new_user_event() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    start_turn(&mut app, "hello".into(), TurnOrigin::Keystroke, &tx);
    let task_id = app.current_task_id.clone().unwrap();
    handle_stream(
        &mut app,
        StreamMsg::TurnLost {
            task_id,
            note: "agent restarted".into(),
            resend: Some("hello".into()),
        },
        &tx,
    );
    let seqs = human_seqs(&app);
    assert_eq!(seqs.len(), 2, "{seqs:?}");
    let params = app.inflight_params.clone().unwrap();
    assert_eq!(params["context"]["channel_seq"], seqs[1]);
}

/// S1: a shell-started turn names the shell Note it was derived from.
#[tokio::test]
async fn a_shell_started_turn_sends_the_notes_seq() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    let (c_tx, _c_rx) = tokio::sync::oneshot::channel();
    let gen_id = app
        .shell
        .begin(shell::OwnedPid::unowned(0), c_tx)
        .expect("slot");
    app.begin_shell("ls");
    app.append_shell_output("a");
    handle_stream(
        &mut app,
        StreamMsg::ShellDone {
            gen_id,
            cmd: "ls".into(),
            end: shell::ShellEnd::Exited(0),
        },
        &tx,
    );
    let id = app.channel.as_ref().unwrap().id.clone();
    let note_seq = mur_channel::ChannelService::open(&app.home)
        .unwrap()
        .load_events(&id)
        .unwrap()
        .iter()
        .rfind(|e| e.payload.get("text").is_some())
        .map(|e| e.seq)
        .unwrap();
    let params = app.inflight_params.clone().expect("turn started");
    assert_eq!(params["context"]["channel_id"], id.as_str());
    assert_eq!(params["context"]["channel_seq"], note_seq);
}

/// A new conversation forgets the old channel's seq.
#[tokio::test]
async fn a_new_session_clears_the_pending_channel() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    start_turn(&mut app, "hello".into(), TurnOrigin::Keystroke, &tx);
    assert!(app.pending_channel.is_some());
    app.start_new_session(Session::create(home.path(), "a").unwrap());
    assert!(app.pending_channel.is_none());
}

/// HITL reviewer (spec §5.1): `start_turn` tags the turn with its origin, and
/// `retry_send` carries that origin to the replay's new task id.
#[tokio::test]
async fn start_turn_records_origin_and_a_replay_keeps_it() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    start_turn(&mut app, "typed".into(), TurnOrigin::Keystroke, &tx);
    let first = app.inflight_params.clone().unwrap();
    let old = first["task_id"].as_str().unwrap().to_string();
    assert_eq!(
        app.reviewer.trusted_messages(&old),
        Some(vec!["typed".into()])
    );

    slash_cmds::retry_send(&mut app, first, &tx);
    let new = app.current_task_id.clone().unwrap();
    assert_ne!(new, old);
    assert_eq!(app.reviewer.trusted_messages(&old), None);
    assert_eq!(
        app.reviewer.trusted_messages(&new),
        Some(vec!["typed".into()])
    );
}

#[tokio::test]
async fn a_generated_turn_has_no_trusted_messages_and_new_clears_all() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    start_turn(&mut app, "built by MUR".into(), TurnOrigin::Generated, &tx);
    let g = app.current_task_id.clone().unwrap();
    assert_eq!(app.reviewer.trusted_messages(&g), None);

    start_turn(&mut app, "typed".into(), TurnOrigin::Keystroke, &tx);
    let k = app.current_task_id.clone().unwrap();
    assert!(app.reviewer.trusted_messages(&k).is_some());
    app.start_new_session(Session::create(&app.home, &app.agent).unwrap());
    assert_eq!(
        app.reviewer.trusted_messages(&k),
        None,
        "/new and /clear reset it"
    );
}

/// `reply_to_seq` of every agent line in channel `id`, oldest first.
fn reply_keys(app: &App, id: &str) -> Vec<Option<u64>> {
    mur_channel::ChannelService::open(&app.home)
        .unwrap()
        .load_events(id)
        .unwrap()
        .iter()
        .filter(|e| matches!(e.actor, ChannelActor::Agent { .. }))
        .map(|e| mur_common::channel::reply_to_seq(&e.payload))
        .collect()
}

fn completed(task_id: &str) -> StreamMsg {
    StreamMsg::Done {
        task_id: task_id.into(),
        task: Box::new(serde_json::json!({
            "id": task_id,
            "state": "completed",
            "messages": [{"role": "agent", "parts": [{"kind": "text", "text": "hi"}]}],
        })),
    }
}

#[tokio::test]
async fn a_reply_names_the_message_its_turn_sent() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    start_turn(&mut app, "hello".into(), TurnOrigin::Keystroke, &tx);
    let (id, seq) = app.pending_channel.clone().unwrap();
    // A `!cmd` that ends mid-turn re-points this at its own Note.
    app.pending_channel = Some((id.clone(), seq + 7));
    let task = app.current_task_id.clone().unwrap();
    handle_stream(&mut app, completed(&task), &tx);
    assert_eq!(reply_keys(&app, &id), vec![Some(seq)]);
}

#[tokio::test]
async fn a_failed_turns_marker_names_the_message_too() {
    let home = tempfile::tempdir().unwrap();
    let mut app = app_in(&home);
    let (tx, _rx) = mpsc::channel(16);
    start_turn(&mut app, "hello".into(), TurnOrigin::Keystroke, &tx);
    let (id, seq) = app.pending_channel.clone().unwrap();
    let task = app.current_task_id.clone().unwrap();
    let failed = StreamMsg::Done {
        task_id: task.clone(),
        task: Box::new(serde_json::json!({
            "id": task,
            "state": "failed",
            "error": { "message": "boom" },
            "usage": { "remembered": true },
        })),
    };
    handle_stream(&mut app, failed, &tx);
    assert_eq!(reply_keys(&app, &id), vec![Some(seq)]);
}

/// The runtime refused the background move, so murmur writes the reply. A
/// lost stream is not the turn's end: its note must not claim the ledger.
#[tokio::test]
async fn a_background_reply_murmur_writes_is_keyed_only_when_the_turn_ended() {
    for lost in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let mut app = app_in(&home);
        let (tx, _rx) = mpsc::channel(16);
        start_turn(&mut app, "hello".into(), TurnOrigin::Keystroke, &tx);
        let (id, seq) = app.pending_channel.clone().unwrap();
        let task = bg_turn::detach_turn(&mut app, &tx).unwrap();
        let refused = StreamMsg::BgResult {
            task_id: task.clone(),
            result: Err("refused".into()),
        };
        handle_stream(&mut app, refused, &tx);
        let end = if lost {
            StreamMsg::TurnLost {
                task_id: task.clone(),
                note: "stream dropped".into(),
                resend: None,
            }
        } else {
            completed(&task)
        };
        handle_stream(&mut app, end, &tx);
        let want = (!lost).then_some(seq);
        assert_eq!(reply_keys(&app, &id), vec![want], "lost: {lost}");
    }
}
