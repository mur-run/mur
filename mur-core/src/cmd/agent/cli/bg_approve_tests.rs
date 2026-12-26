//! `/approve` / `/deny` pick a parked call without ever guessing between two.

use super::*;
use crate::cmd::agent::cli::app::{SlashCmd, parse_slash};

fn call(id: &str, channel: Option<&str>, label: &str) -> ParkedCall {
    ParkedCall {
        hitl_id: id.into(),
        tool_name: "bash".into(),
        label: label.into(),
        detail: None,
        channel_id: channel.map(str::to_string),
    }
}

fn parked(calls: Vec<ParkedCall>) -> Parked {
    Parked { calls }
}

#[test]
fn parses_approve_and_deny_with_and_without_an_id() {
    assert_eq!(
        parse_slash("/approve"),
        Some(SlashCmd::Approve {
            id: None,
            allow: true
        })
    );
    assert_eq!(
        parse_slash("/deny 0199ab"),
        Some(SlashCmd::Approve {
            id: Some("0199ab".into()),
            allow: false
        })
    );
}

#[test]
fn no_id_answers_the_single_call_in_front() {
    let p = parked(vec![
        call("aaa-1", Some("c1"), "bash: ls"),
        call("bbb-2", Some("c2"), "bash: rm"),
    ]);
    assert_eq!(pick(&p, None, Some("c1")), Pick::One(&p.calls[0]));
}

#[test]
fn no_id_with_two_here_lists_instead_of_guessing() {
    let p = parked(vec![
        call("aaa-1", Some("c1"), "a"),
        call("aaa-2", Some("c1"), "b"),
    ]);
    assert!(matches!(pick(&p, None, Some("c1")), Pick::Many(v) if v.len() == 2));
}

#[test]
fn no_id_with_none_here_lists_what_waits_elsewhere() {
    let p = parked(vec![call("aaa-1", Some("c2"), "a")]);
    assert!(matches!(pick(&p, None, Some("c1")), Pick::Many(v) if v.len() == 1));
    // Not even a channel in front: still never answers by default.
    assert!(matches!(pick(&p, None, None), Pick::Many(_)));
}

#[test]
fn nothing_parked_says_so() {
    assert!(matches!(
        pick(&Parked::default(), None, Some("c1")),
        Pick::None(_)
    ));
}

#[test]
fn an_id_prefix_matches_across_channels_and_refuses_ambiguity() {
    let p = parked(vec![
        call("0199aa-1", Some("c1"), "a"),
        call("0199aa-2", Some("c2"), "b"),
    ]);
    assert_eq!(
        pick(&p, Some("0199aa-2"), Some("c1")),
        Pick::One(&p.calls[1])
    );
    assert!(matches!(pick(&p, Some("0199aa"), Some("c1")), Pick::Many(v) if v.len() == 2));
    assert!(matches!(pick(&p, Some("zz"), Some("c1")), Pick::None(m) if m.contains("zz")));
}

#[test]
fn answer_lines_show_ids_that_tell_calls_apart() {
    // Same millisecond: the first 13 chars collide, so the width grows.
    let p = parked(vec![
        call("0199aaaabbbbXc-1", Some("c1"), "bash: ls"),
        call("0199aaaabbbbXc-2", Some("c1"), ""),
    ]);
    let lines = answer_lines(p.calls.iter(), short_ids(&p));
    assert!(
        lines[0].contains("/approve 0199aaaabbbbXc-1"),
        "{}",
        lines[0]
    );
    assert!(lines[0].contains("bash: ls"), "{}", lines[0]);
    // No label: the tool name stands in.
    assert!(lines[1].contains("bash —"), "{}", lines[1]);
    assert!(lines[1].contains("/deny 0199aaaabbbbXc-2"), "{}", lines[1]);
}

#[test]
fn a_failed_answer_is_never_reported_as_landed() {
    let c = call("x", None, "bash: ls");
    let gone = failure_note(&c, "agent 'mur' is not running");
    assert!(gone.contains("not running"), "{gone}");
    let stale = failure_note(&c, "approval expired");
    assert!(stale.contains("no longer waiting"), "{stale}");
    for n in [gone, stale] {
        assert!(
            !n.starts_with("approved") && !n.starts_with("denied"),
            "{n}"
        );
    }
}

fn app_in_channel(id: &str) -> App {
    let mut app = App::test_fixture_unpersisted();
    app.channel = Some(crate::cmd::agent::cli::persist::ChannelMeta {
        id: id.into(),
        ordinal: 1,
        handle: id.into(),
    });
    app
}

#[test]
fn a_busy_conversation_names_only_its_own_waiting_calls() {
    let mut app = app_in_channel("c1");
    let p = parked(vec![
        call("aaa-1", Some("c1"), "bash: ls"),
        call("bbb-2", Some("c2"), "bash: rm"),
        call("ccc-3", None, "ssh: host"),
    ]);
    on_busy_parked(&mut app, &p, "c1");
    let text = &app.messages.last().expect("a notice").text;
    assert!(text.contains("waiting for your approval"), "{text}");
    assert!(text.contains("/approve aaa-1"), "{text}");
    assert!(text.contains("/deny aaa-1"), "{text}");
    assert!(!text.contains("bbb-2") && !text.contains("ccc-3"), "{text}");
}

#[test]
fn a_busy_conversation_with_nothing_waiting_claims_nothing() {
    let mut app = app_in_channel("c1");
    let before = app.messages.len();
    on_busy_parked(&mut app, &Parked::default(), "c1");
    let elsewhere = parked(vec![call("bbb-2", Some("c2"), "bash: rm")]);
    on_busy_parked(&mut app, &elsewhere, "c1");
    // Switched away before the answer came back.
    on_busy_parked(&mut app, &elsewhere, "c2");
    assert_eq!(app.messages.len(), before);
}

/// Both ways a refusal reaches murmur (a failed task, a dial error) look the
/// approvals up, and only for busy.
#[tokio::test]
async fn only_a_busy_refusal_looks_up_what_is_waiting() {
    use crate::cmd::agent::cli::stream_handler::handle_stream;
    let send = |refusal: &str, as_task: bool| {
        let mut app = app_in_channel("c1");
        // An empty home: no agent runs there, so the lookup finds nothing.
        let home = tempfile::tempdir().unwrap();
        app.home = home.path().to_path_buf();
        app.current_task_id = Some("t1".into());
        app.streaming = true;
        let (tx, rx) = mpsc::channel(4);
        let msg = if as_task {
            StreamMsg::Done {
                task_id: "t1".into(),
                task: Box::new(serde_json::json!({
                    "id": "t1",
                    "state": "failed",
                    "error": {"code": "X", "message": refusal},
                })),
            }
        } else {
            StreamMsg::Err {
                task_id: "t1".into(),
                error: format!(
                    r#"agent 'a' returned error: {{"code":-32026,"message":"{refusal}"}}"#
                ),
            }
        };
        handle_stream(&mut app, msg, &tx);
        drop(tx);
        (home, rx)
    };
    for as_task in [true, false] {
        let (_home, mut rx) = send("conversation busy: c1", as_task);
        assert!(
            matches!(rx.recv().await, Some(StreamMsg::BusyParked { channel_id, .. }) if channel_id == "c1"),
            "as_task={as_task}"
        );
        let (_home, mut rx) = send("conversation repairing: c1", as_task);
        assert!(rx.recv().await.is_none(), "as_task={as_task}");
    }
}

/// Two calls can share a label. Showing one never approves the other.
#[test]
fn only_the_call_shown_in_full_can_be_approved() {
    let mut app = app_in_channel("c1");
    assert_eq!(seen_hash(&app, "aaa-1"), None);
    let full = serde_json::json!({
        "tool_name": "bash",
        "tool_input": {"command": "git push origin main --force"},
    });
    note_shown(&mut app, &call("aaa-1", None, "bash: git"), &full);
    let text = &app.messages.last().unwrap().text;
    assert!(text.contains("git push origin main --force"), "{text}");
    assert_eq!(
        seen_hash(&app, "aaa-1"),
        Some(mur_common::hitl::shown::of_call(&full))
    );
    assert_eq!(seen_hash(&app, "aaa-2"), None);
}

#[test]
fn the_first_approve_says_where_typed_input_goes() {
    let mut app = app_in_channel("c1");
    let mut waiting = call("aaa-1", Some("c1"), "bash: mur pty send");
    waiting.detail = Some("d-9f31c2ab ▸ ls ⏎\nopened with: ssh deploy@prod".into());
    let full = serde_json::json!({
        "tool_name": "bash",
        "tool_input": {"command": "mur pty send d-9f31c2ab ls Enter"},
    });
    note_shown(&mut app, &waiting, &full);
    let text = &app.messages.last().unwrap().text;
    assert!(text.contains("not approved yet"), "{text}");
    assert!(text.contains("opened with: ssh deploy@prod"), "{text}");
}

#[test]
fn an_allow_without_the_shown_call_is_never_sent() {
    let home = tempfile::tempdir().unwrap();
    let c = call("aaa-1", None, "bash: ls");
    let e = respond(home.path().into(), "a".into(), c, true, None).unwrap_err();
    assert!(e.contains("not shown in full"), "{e}");
}
