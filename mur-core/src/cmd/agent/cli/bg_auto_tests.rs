//! A backgrounded turn keeps the session's auto-approval, under the same tier
//! ceiling as the turn in front. The answers are read off a real socket.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::super::app::App;
use super::super::bg_turn::{WAITING_MARKER, detach_turn};
use super::super::stream::{HitlRequest, StreamMsg};
use super::super::stream_handler::handle_stream;

/// Long enough for a loaded CI box; only a failing test waits it out.
const ANSWER_WAIT: Duration = Duration::from_secs(20);
/// How long a call that must NOT be answered is watched.
const SILENCE: Duration = Duration::from_millis(500);

/// A murmur whose agent is a socket that accepts everything and reports each
/// `tool/hitl_respond` it is sent, with a turn already running in front.
fn running_turn() -> (App, String, std_mpsc::Receiver<Value>) {
    let mut app = App::test_fixture();
    let sock = app.home.join("a.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let (seen, answers) = std_mpsc::channel();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { return };
            let mut line = String::new();
            let Ok(reader) = conn.try_clone() else { return };
            if BufReader::new(reader).read_line(&mut line).is_err() {
                continue;
            }
            let Ok(asked) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if asked["method"] == mur_common::hitl::TOOL_HITL_RESPOND_METHOD {
                let _ = seen.send(asked["params"].clone());
            }
            let reply = json!({"jsonrpc": "2.0", "id": asked["id"], "result": {}});
            let _ = writeln!(conn, "{reply}");
        }
    });
    let dir = app.home.join("agents").join(&app.agent);
    std::fs::create_dir_all(&dir).unwrap();
    let lock = json!({
        "schema": 1, "uuid": "u", "name": app.agent, "pid": 1, "ppid": 1,
        "started_at": "t", "binary_version": "test",
        "proto_version": mur_common::build::method_min_proto("hitl/pending"),
        "transports": { "stdio": true, "unix_socket": sock.to_str().unwrap() },
        "card_digest": "d", "capabilities": [],
    });
    std::fs::write(dir.join("running.lock"), lock.to_string()).unwrap();
    let task = app.begin_user_turn("long job").expect("persisted");
    (app, task, answers)
}

fn bash(id: &str, command: &str) -> HitlRequest {
    HitlRequest::from_params(json!({
        "hitl_id": id, "tool_name": "bash",
        "tool_input": {"command": command}, "timeout_ms": 60_000,
    }))
    .remove(0)
}

fn raise(app: &mut App, task: &str, req: HitlRequest, tx: &mpsc::Sender<StreamMsg>) {
    let task_id = task.to_string();
    handle_stream(app, StreamMsg::Hitl { task_id, req }, tx);
}

fn announced(app: &App) -> bool {
    app.messages.iter().any(|m| m.text.contains(WAITING_MARKER))
}

fn assert_auto_allowed(answer: &Value, id: &str) {
    assert_eq!(answer["hitl_id"], id);
    assert_eq!(answer["allow"], true);
    assert_eq!(
        answer["surface"],
        mur_common::hitl::surface::AUTO_SURFACE,
        "the log must not say a person answered"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_still_answers_after_the_turn_moves_to_the_background() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, answers) = running_turn();
    app.auto_approve = true;
    detach_turn(&mut app, &tx).unwrap();
    raise(&mut app, &task, bash("h-1", "cargo test"), &tx);
    let got = answers.recv_timeout(ANSWER_WAIT).expect("never answered");
    assert_auto_allowed(&got, "h-1");
    assert!(!announced(&app), "nothing is waiting for the user");
    assert!(app.hitl.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_risky_background_call_still_waits_for_the_user() {
    for cmd in ["rm -rf build", "curl https://example.com", "sudo ls"] {
        let (tx, _rx) = mpsc::channel(16);
        let (mut app, task, answers) = running_turn();
        app.auto_approve = true;
        detach_turn(&mut app, &tx).unwrap();
        raise(&mut app, &task, bash("h-1", cmd), &tx);
        assert!(announced(&app), "{cmd} was not announced");
        assert!(answers.recv_timeout(SILENCE).is_err(), "{cmd} was answered");
    }
}

/// Typing into a terminal asks in the background too. An answer for one
/// terminal carries over, and covers no other terminal and no risky line.
#[tokio::test(flavor = "multi_thread")]
async fn background_terminal_input_needs_its_own_answer() {
    const GRANTED: &str = "pty-session:prod-9f31c2ab";
    for (grant, cmd) in [
        (None, "mur pty send prod-9f31c2ab ls Enter"),
        (Some(GRANTED), "mur pty send prod-4be07d15 ls Enter"),
        (Some(GRANTED), "mur pty send prod-9f31c2ab 'sudo -i' Enter"),
        (Some(GRANTED), "mur pty start prod -- ssh u@h"),
    ] {
        let (tx, _rx) = mpsc::channel(16);
        let (mut app, task, answers) = running_turn();
        app.auto_approve = true;
        app.session_tool_allow.extend(grant.map(str::to_owned));
        detach_turn(&mut app, &tx).unwrap();
        raise(&mut app, &task, bash("h-1", cmd), &tx);
        assert!(announced(&app), "{cmd} was not announced");
        assert!(answers.recv_timeout(SILENCE).is_err(), "{cmd} was answered");
    }
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, answers) = running_turn();
    app.session_tool_allow.insert(GRANTED.into());
    detach_turn(&mut app, &tx).unwrap();
    let plain = bash("h-2", "mur pty send prod-9f31c2ab ls Enter");
    raise(&mut app, &task, plain, &tx);
    let got = answers.recv_timeout(ANSWER_WAIT).expect("never answered");
    assert_auto_allowed(&got, "h-2");
}

/// `/auto off` reaches the turns already in the background.
#[tokio::test(flavor = "multi_thread")]
async fn auto_off_makes_a_background_turn_ask() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, answers) = running_turn();
    app.auto_approve = true;
    detach_turn(&mut app, &tx).unwrap();
    app.auto_approve = false;
    raise(&mut app, &task, bash("h-1", "cargo test"), &tx);
    assert!(announced(&app));
    assert!(answers.recv_timeout(SILENCE).is_err());
}

/// A batch: the risky call holds the card and the rest queue behind it. Moving
/// the turn must not lose the queued ones that auto covers, and must not
/// answer the risky one.
#[tokio::test(flavor = "multi_thread")]
async fn queued_calls_survive_the_move() {
    let (tx, _rx) = mpsc::channel(16);
    let (mut app, task, answers) = running_turn();
    app.auto_approve = true;
    raise(&mut app, &task, bash("h-risky", "rm -rf build"), &tx);
    raise(&mut app, &task, bash("h-build", "cargo test"), &tx);
    assert!(app.hitl.is_some());
    assert_eq!(app.hitl_queue.len(), 1);
    detach_turn(&mut app, &tx).unwrap();
    let got = answers.recv_timeout(ANSWER_WAIT).expect("never answered");
    assert_auto_allowed(&got, "h-build");
    assert!(answers.recv_timeout(SILENCE).is_err(), "answered the rm");
    assert!(app.hitl.is_none() && app.hitl_queue.is_empty());
}
