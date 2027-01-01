//! `notify_tests`, moved out of `cli/mod.rs` for CLAUDE.md §4's 800-line rule.

use super::super::persist::ChannelMeta;
use super::super::stream::HitlRequest;
use super::super::*;

#[test]
fn notify_script_escapes_quotes() {
    let s = notify_script("rustsmith", r#"finished "the" task"#);
    assert!(s.contains("display notification"));
    // clean title → PLAIN quote delimiters
    assert!(s.contains(r#"with title "rustsmith""#));
    // embedded quotes in the message ARE escaped to \"
    assert!(s.contains(r#"finished \"the\" task"#));
    // the full message is wrapped in plain delimiters
    assert!(s.contains(r#"display notification "finished \"the\" task""#));
}

#[test]
fn bundle_id_lookup_covers_common_terminals() {
    use super::super::bundle_id_for_term_program;
    assert_eq!(
        bundle_id_for_term_program("ghostty"),
        Some("com.mitchellh.ghostty")
    );
    // casing varies between terminals and shells
    assert_eq!(
        bundle_id_for_term_program("GHOSTTY"),
        Some("com.mitchellh.ghostty")
    );
    assert_eq!(
        bundle_id_for_term_program("iTerm.app"),
        Some("com.googlecode.iterm2")
    );
    assert_eq!(
        bundle_id_for_term_program("Apple_Terminal"),
        Some("com.apple.Terminal")
    );
    // unknown terminal → no guess, so the click never lands on the wrong app
    assert_eq!(bundle_id_for_term_program("some-unknown-term"), None);
    assert_eq!(bundle_id_for_term_program(""), None);
}

#[test]
fn notifier_args_starting_with_dash_are_not_read_as_flags() {
    use super::super::sanitize_notifier_arg;
    // a leading `-` would be parsed as the next option key, losing the text
    assert_eq!(sanitize_notifier_arg("-title stolen"), " -title stolen");
    assert_eq!(sanitize_notifier_arg("--message"), " --message");
    // ordinary text is passed through untouched
    assert_eq!(sanitize_notifier_arg("rustsmith"), "rustsmith");
    assert_eq!(sanitize_notifier_arg("done — 3 files"), "done — 3 files");
    assert_eq!(sanitize_notifier_arg(""), "");
}

/// A window nobody is looking at, on conversation #7, with a turn running.
fn unfocused() -> App {
    let mut app = App::test_fixture_unpersisted();
    app.focused = false;
    app.current_task_id = Some(TASK.into());
    app.channel = Some(ChannelMeta {
        id: "019ff831dead".into(),
        ordinal: 7,
        handle: "019ff831".into(),
    });
    app
}

const TASK: &str = "t1";

/// Deliver `msg` and return the notifications it sent.
fn sent_by(app: &mut App, msg: StreamMsg) -> Vec<(String, String)> {
    let (tx, _rx) = mpsc::channel(16);
    handle_stream(app, msg, &tx);
    take_sent()
}

fn approval(command: &str) -> StreamMsg {
    let req = HitlRequest::from_params(serde_json::json!({
        "hitl_id": "h-1", "tool_name": "bash",
        "tool_input": {"command": command}, "timeout_ms": 60_000,
    }))
    .remove(0);
    StreamMsg::Hitl {
        task_id: TASK.into(),
        req,
    }
}

/// With several windows open, `mur: Tool approval needed: bash` said neither
/// which one was waiting nor what for.
#[tokio::test]
async fn an_approval_names_its_conversation_and_the_command() {
    let sent = sent_by(&mut unfocused(), approval("cd /x && sudo make install"));
    let text = "Approval needed: bash [privileged: sudo]: sudo make install";
    assert_eq!(sent, [("a#7".to_string(), text.to_string())]);
}

/// It also shows on a locked screen.
#[tokio::test]
async fn an_approval_notification_holds_no_secret() {
    let sent = sent_by(&mut unfocused(), approval("sudo PASSWORD=hunter2 make x"));
    assert_eq!(sent.len(), 1);
    assert!(!sent[0].1.contains("hunter2"), "{sent:?}");
}

#[tokio::test]
async fn the_end_of_a_turn_names_its_conversation() {
    let done = StreamMsg::Done {
        task_id: TASK.into(),
        task: Box::new(serde_json::json!({})),
    };
    let sent = sent_by(&mut unfocused(), done);
    assert_eq!(sent, [("a#7".to_string(), "Turn finished".to_string())]);
}

/// Before the first message is saved there is no number to show.
#[tokio::test]
async fn without_a_conversation_the_agent_is_named() {
    let mut app = unfocused();
    app.channel = None;
    let sent = sent_by(&mut app, approval("sudo ls"));
    assert_eq!(sent[0].0, "a");
}

#[tokio::test]
async fn a_focused_window_sends_nothing() {
    let mut app = unfocused();
    app.focused = true;
    assert!(sent_by(&mut app, approval("sudo ls")).is_empty());
}
