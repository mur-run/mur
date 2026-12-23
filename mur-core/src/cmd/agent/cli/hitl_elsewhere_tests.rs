use super::super::*;
use super::*;
use crossterm::event::{KeyEvent, KeyEventState};
use serde_json::json;

fn req(id: &str) -> HitlRequest {
    HitlRequest::from_params(json!({
        "hitl_id": id, "tool_name": SSH_SIGN_TOOL, "tool_input": {}, "timeout_ms": 300_000,
        "risk": mur_agent_runtime::hitl::ssh_gate::SSH_SIGN_RISK,
    }))
    .remove(0)
}

fn elsewhere(id: &str, allow: Option<bool>) -> StreamMsg {
    StreamMsg::HitlElsewhere {
        hitl_id: id.into(),
        allow,
    }
}

fn press(code: KeyCode) -> Event {
    Event::Key(KeyEvent {
        code,
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    })
}

fn last(app: &App) -> String {
    app.messages
        .last()
        .map(|m| m.text.clone())
        .unwrap_or_default()
}

/// The card goes, the keyboard is the composer's again, and one line says
/// what the other window decided. The turn it came with may be long over.
#[tokio::test]
async fn an_answer_in_another_window_closes_the_card_and_says_so() {
    let (tx, _rx) = mpsc::channel(8);
    for (allow, zh, en) in [
        (true, "已在其他 SESSION 同意", "approved in another session"),
        (false, "已在其他 SESSION 拒絕", "denied in another session"),
    ] {
        let mut app = App::test_fixture_unpersisted();
        app.current_task_id = None;
        app.hitl = Some(req("h1"));
        handle_stream(&mut app, elsewhere("h1", Some(allow)), &tx);
        assert!(app.hitl.is_none());
        let line = last(&app);
        assert!(line.contains(zh) && line.contains(en), "{line}");
        handle_event(&mut app, press(KeyCode::Char('h')), &tx).await;
        assert_eq!(app.input_text(), "h", "keys reach the composer");
    }
}

/// A queued card goes too, and other cards and already-answered ones are
/// left alone without a word.
#[test]
fn only_the_named_card_goes() {
    let mut app = App::test_fixture_unpersisted();
    app.hitl = Some(req("h1"));
    app.hitl_queue.push_back(("t".into(), req("h2")));
    close(&mut app, "h2", Some(true));
    assert!(app.hitl_queue.is_empty());
    assert_eq!(app.hitl.as_ref().unwrap().hitl_id, "h1");
    let said = app.messages.len();
    close(&mut app, "gone", Some(true));
    assert_eq!(app.messages.len(), said, "this window answered that one");
}

/// The key meant for the closed card must not answer the one that replaces
/// it; after the guard the new card answers normally.
#[tokio::test]
async fn a_key_meant_for_the_closed_card_does_not_answer_the_next() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::test_fixture_unpersisted();
    app.current_task_id = Some("t".into());
    app.hitl = Some(req("h1"));
    app.hitl_queue.push_back(("t".into(), req("h2")));
    handle_stream(&mut app, elsewhere("h1", Some(true)), &tx);
    promote_queued_hitl(&mut app, &tx);
    assert_eq!(app.hitl.as_ref().unwrap().hitl_id, "h2");
    for k in [
        KeyCode::Char('y'),
        KeyCode::Char('1'),
        KeyCode::Enter,
        KeyCode::Esc,
    ] {
        handle_event(&mut app, press(k), &tx).await;
        assert!(app.hitl.is_some(), "{k:?} answered the wrong card");
    }
    app.hitl_swapped_at = Some(Instant::now() - SWAP_GUARD);
    handle_event(&mut app, press(KeyCode::Char('y')), &tx).await;
    assert!(app.hitl.is_none());
}

#[test]
fn settled_reads_pending_then_answered() {
    let waits = json!({ "pending": [{ "hitl_id": "h1" }], "answered": [] });
    assert_eq!(settled(&waits, "h1"), None);
    let done = json!({ "pending": [], "answered": [{ "hitl_id": "h1", "allow": false }] });
    assert_eq!(settled(&done, "h1"), Some(Some(false)));
    // An older runtime, or one that restarted.
    assert_eq!(settled(&json!({ "pending": [] }), "h1"), Some(None));
    assert_eq!(settled(&json!({}), "h1"), None, "not a listing");
}

/// A running agent that answers one dial per entry: the method it must be
/// asked for, and the `result` or `error` it sends back.
#[cfg(unix)]
fn agent_answering(replies: Vec<(&'static str, Value)>) -> tempfile::TempDir {
    use std::io::{BufRead, BufReader, Write};
    let tmp = tempfile::TempDir::new().unwrap();
    let sock = tmp.path().join("a.sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    std::thread::spawn(move || {
        for (method, mut reply) in replies {
            let (mut conn, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(conn.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let asked: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(asked["method"], method);
            reply["jsonrpc"] = json!("2.0");
            reply["id"] = asked["id"].clone();
            writeln!(conn, "{reply}").unwrap();
        }
    });
    let dir = tmp.path().join("agents").join("coder");
    std::fs::create_dir_all(&dir).unwrap();
    let lock = json!({
        "schema": 1, "uuid": "u", "name": "coder", "pid": 1, "ppid": 1,
        "started_at": "t", "binary_version": "test", "proto_version": mur_common::build::method_min_proto("hitl/pending"),
        "transports": { "stdio": true, "unix_socket": sock.to_str().unwrap() },
        "card_digest": "d", "capabilities": [],
    });
    std::fs::write(dir.join("running.lock"), lock.to_string()).unwrap();
    tmp
}

/// The whole path over a real socket: the card waits while the agent still
/// lists the call, and the answer given elsewhere arrives as one message.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_watcher_reports_an_answer_given_elsewhere() {
    let tmp = agent_answering(vec![
        (
            "hitl/pending",
            json!({ "result": { "pending": [{ "hitl_id": "h1" }], "answered": [] } }),
        ),
        (
            "hitl/pending",
            json!({ "result": { "pending": [], "answered": [{ "hitl_id": "h1", "allow": true }] } }),
        ),
    ]);

    let (tx, mut rx) = mpsc::channel(8);
    let start = Instant::now();
    watch(tmp.path().into(), "coder".into(), &req("h1"), tx);
    let got = tokio::time::timeout(Duration::from_secs(20), rx.recv())
        .await
        .expect("the watcher never reported");
    match got {
        Some(StreamMsg::HitlElsewhere { hitl_id, allow }) => {
            assert_eq!((hitl_id.as_str(), allow), ("h1", Some(true)));
        }
        _ => panic!("expected HitlElsewhere"),
    }
    assert!(
        start.elapsed() >= CHECK_EVERY * 2,
        "reported while it waited"
    );
}

/// Press `n` on a shared card, let the agent answer the denial with `reply`,
/// and return what the transcript gained: before the reply, and in all.
#[cfg(unix)]
async fn deny_shared_card(reply: Value) -> (Vec<String>, Vec<String>) {
    let tmp = agent_answering(vec![("tool/hitl_respond", reply)]);
    let (tx, mut rx) = mpsc::channel(8);
    let mut app = App::test_fixture_unpersisted();
    app.home = tmp.path().into();
    app.agent = "coder".into();
    app.current_task_id = None;
    app.hitl = Some(req("h1"));
    let from = app.messages.len();
    let said = |app: &App| -> Vec<String> {
        app.messages[from..]
            .iter()
            .map(|m| m.text.clone())
            .collect()
    };
    handle_event(&mut app, press(KeyCode::Char('n')), &tx).await;
    assert!(app.hitl.is_none(), "the card closes at once");
    let before = said(&app);
    let msg = tokio::time::timeout(Duration::from_secs(20), rx.recv())
        .await
        .expect("the outcome was never reported")
        .unwrap();
    handle_stream(&mut app, msg, &tx);
    (before, said(&app))
}

/// Another window approved first and this one had not closed its card yet:
/// the `n` pressed here lost, so the transcript must never say "denied".
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_denial_that_lost_to_another_window_is_never_shown_as_denied() {
    let (before, all) = deny_shared_card(json!({
        "error": { "code": -32014, "message": "approval already answered: approved" }
    }))
    .await;
    assert!(
        before.is_empty(),
        "claimed an outcome too early: {before:?}"
    );
    assert_eq!(all, [note(SSH_SIGN_TOOL, Some(true))]);
}

/// A denial the agent accepted still leaves its row, and only one.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_denial_the_agent_accepted_is_shown_once() {
    let (before, all) = deny_shared_card(json!({ "result": {} })).await;
    assert!(
        before.is_empty(),
        "claimed an outcome too early: {before:?}"
    );
    assert_eq!(all.len(), 1, "{all:?}");
    assert!(all[0].ends_with("— denied"), "{all:?}");
}

/// The "don't ask again" row on a card that cannot be remembered must not say
/// it approved anything: another window may already have denied the call.
#[tokio::test]
async fn an_unrememberable_grant_does_not_claim_the_call_was_approved() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::test_fixture_unpersisted();
    app.hitl = Some(req("h1"));
    handle_event(&mut app, press(KeyCode::Char('2')), &tx).await;
    assert!(app.hitl.is_none());
    let line = last(&app);
    assert!(line.contains("can't be remembered"), "{line}");
    assert!(!line.contains("approved"), "{line}");
}
