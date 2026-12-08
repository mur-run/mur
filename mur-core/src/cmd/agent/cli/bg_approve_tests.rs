//! `/approve` / `/deny` pick a parked call without ever guessing between two.

use super::*;
use crate::cmd::agent::cli::app::{SlashCmd, parse_slash};

fn call(id: &str, channel: Option<&str>, label: &str) -> ParkedCall {
    ParkedCall {
        hitl_id: id.into(),
        tool_name: "bash".into(),
        label: label.into(),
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
