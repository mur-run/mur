use super::*;
use serde_json::json;

/// `write_file` is keyed on its name by `session_grant`; `rm -rf` has no key.
fn write_call(id: &str) -> Value {
    json!({ "hitl_id": id, "tool_name": "write_file", "tool_input": { "path": "/x/y" } })
}

fn batch(calls: Vec<Value>) -> Value {
    json!({ "batch_id": "b", "calls": calls })
}

#[test]
fn an_ungranted_batch_asks_and_offers_the_key() {
    let s = SessionAllow::default();
    let Plan::Ask(calls) = plan(&s, "a", Some("c1"), &batch(vec![write_call("h1")])) else {
        panic!("nothing granted yet: must ask");
    };
    assert_eq!(calls[0].grant.as_ref().unwrap().0, "write_file");
}

#[test]
fn a_granted_key_auto_allows_in_its_own_channel_only() {
    let s = SessionAllow::default();
    s.grant("a", "c1", "write_file");
    let b = batch(vec![write_call("h1")]);
    assert!(matches!(plan(&s, "a", Some("c1"), &b), Plan::AutoAllow(_)));
    assert!(matches!(plan(&s, "a", Some("c2"), &b), Plan::Ask(_)));
    assert!(matches!(plan(&s, "other", Some("c1"), &b), Plan::Ask(_)));
}

/// The "latest channel" fallback has no defined scope: never auto, never offered.
#[test]
fn no_channel_never_auto_allows_or_offers() {
    let s = SessionAllow::default();
    s.grant("a", "c1", "write_file");
    let Plan::Ask(calls) = plan(&s, "a", None, &batch(vec![write_call("h1")])) else {
        panic!("no channel: must ask");
    };
    assert!(calls[0].grant.is_none());
}

/// All-or-nothing: one uncovered call sends the whole batch to the operator.
#[test]
fn a_partly_covered_batch_asks_for_every_call() {
    let s = SessionAllow::default();
    s.grant("a", "c1", "write_file");
    let rm = json!({ "hitl_id": "h2", "tool_name": "bash", "tool_input": { "command": "rm -rf build" } });
    let Plan::Ask(calls) = plan(&s, "a", Some("c1"), &batch(vec![write_call("h1"), rm])) else {
        panic!("rm -rf is not covered: must ask");
    };
    assert_eq!(calls.len(), 2);
    assert!(calls[1].grant.is_none());
}

/// The declared `risk` is forwarded to `session_grant`, so a profile marking the
/// tool destructive removes a grant made earlier by name.
#[test]
fn a_declared_risk_overrides_a_remembered_key() {
    let s = SessionAllow::default();
    s.grant("a", "c1", "write_file");
    let mut call = write_call("h1");
    call["risk"] = json!("destructive");
    assert!(matches!(
        plan(&s, "a", Some("c1"), &batch(vec![call])),
        Plan::Ask(_)
    ));
}

#[test]
fn reset_forgets_every_channel_of_that_agent_only() {
    let s = SessionAllow::default();
    s.grant("a", "c1", "write_file");
    s.grant("a", "c2", "write_file");
    s.grant("b", "c1", "write_file");
    s.reset("a");
    assert!(!s.contains("a", "c1", "write_file"));
    assert!(!s.contains("a", "c2", "write_file"));
    assert!(s.contains("b", "c1", "write_file"));
}

/// A legacy payload (no `calls`) is one call and gets the same treatment.
#[test]
fn a_legacy_single_call_payload_is_planned() {
    let s = SessionAllow::default();
    s.grant("a", "c1", "write_file");
    let legacy =
        json!({ "hitl_id": "h1", "tool_name": "write_file", "tool_input": { "path": "/x/y" } });
    assert!(matches!(
        plan(&s, "a", Some("c1"), &legacy),
        Plan::AutoAllow(_)
    ));
}

#[test]
fn the_event_carries_the_grant_and_the_auto_flag() {
    let s = SessionAllow::default();
    let p = batch(vec![write_call("h1")]);
    let Plan::Ask(calls) = plan(&s, "a", Some("c1"), &p) else {
        panic!()
    };
    let ev = event_payload("a", Some("c1"), &p, &calls, &Terminals::default(), false);
    assert_eq!(ev["auto_allowed"], json!(false));
    assert_eq!(ev["channel_id"], json!("c1"));
    assert_eq!(ev["calls"][0]["session_grant"]["key"], json!("write_file"));
}

const PROD: &str = "prod-9f31c2ab";

fn send(name: &str, args: &str) -> Value {
    let cmd = format!("mur pty send {name} {args}");
    json!({ "hitl_id": "h1", "tool_name": "bash", "tool_input": { "command": cmd } })
}

#[test]
fn a_terminal_grant_covers_that_terminal_in_its_channel_only() {
    let s = SessionAllow::default();
    s.grant("a", "c1", "pty-session:prod-9f31c2ab");
    let asks = |channel, call| {
        matches!(
            plan(&s, "a", Some(channel), &batch(vec![call])),
            Plan::Ask(_)
        )
    };
    assert!(!asks("c1", send(PROD, "ls Enter")));
    assert!(asks("c2", send(PROD, "ls Enter")));
    assert!(asks("c1", send("prod-4be07d15", "ls Enter")));
    assert!(asks("c1", send("prod-x4be07d15", "ls Enter")));
    assert!(asks("c1", send(PROD, "Up Enter")));
}

#[test]
fn the_card_gets_the_decoded_input_and_the_program() {
    let seen = TerminalsState::default();
    let step = |completed, v: Value| mur_core::a2a_dial::parse_step(&v, completed);
    let start = json!({ "command": "mur pty start prod -- ssh u@h" });
    seen.on_step(
        "a",
        &step(
            false,
            json!({ "step_id": "s", "name": "bash", "args": start }),
        ),
    );
    let out = format!("started {PROD}\n");
    seen.on_step(
        "a",
        &step(true, json!({ "step_id": "s", "ok": true, "output": out })),
    );

    let p = batch(vec![send(PROD, "l s Enter")]);
    let Plan::Ask(calls) = plan(&SessionAllow::default(), "a", Some("c1"), &p) else {
        panic!()
    };
    let lines = |agent| {
        event_payload(agent, Some("c1"), &p, &calls, &seen.seen(agent), false)["calls"][0]
            ["terminal_lines"]
            .clone()
    };
    assert_eq!(
        lines("a"),
        json!(["prod-9f31c2ab ▸ ls ⏎", "opened with: ssh u@h"])
    );
    assert!(lines("other")[1].as_str().unwrap().contains("unknown"));
    let ev = event_payload("a", Some("c1"), &p, &calls, &seen.seen("a"), false);
    assert_eq!(ev["calls"][0]["session_grant"]["terminal"], json!(true));
}

/// The raw input below the card is JSON, which does not escape U+202E.
#[test]
fn opening_a_terminal_shows_the_command_with_nothing_hidden() {
    let cmd = "MUR_HOME=/tmp/m mur pty start p -- ssh u@h 'x\u{202e}y'";
    let call = json!({
        "call_id": "1", "tool_name": "bash", "tool_input": { "command": cmd },
    });
    let p = batch(vec![call]);
    let Plan::Ask(calls) = plan(&SessionAllow::default(), "a", Some("c1"), &p) else {
        panic!()
    };
    let out = event_payload("a", Some("c1"), &p, &calls, &Terminals::default(), false);
    let lines = out["calls"][0]["terminal_lines"].as_array().unwrap();
    assert!(
        lines[0].as_str().unwrap().contains(r"x\u{202e}y"),
        "{lines:?}"
    );
    assert_eq!(lines.len(), 2, "{lines:?}");
}

#[test]
fn terminal_lines_from_the_agent_are_dropped() {
    let mut call = write_call("h1");
    call["terminal_lines"] = json!(["forged"]);
    let p = batch(vec![call]);
    let Plan::Ask(calls) = plan(&SessionAllow::default(), "a", Some("c1"), &p) else {
        panic!()
    };
    let ev = event_payload("a", Some("c1"), &p, &calls, &Terminals::default(), false);
    assert_eq!(ev["calls"][0].get("terminal_lines"), None);
}

/// The card sends this hash back with the answer, so it must be the one the
/// runtime computes for the call it sent. A legacy payload hashes the same.
#[test]
fn the_event_carries_the_hash_of_the_call_as_received() {
    let s = SessionAllow::default();
    let mut call = write_call("h1");
    call["risk"] = json!("write");
    call["prompt"] = json!("Sign in to the test host");
    let want = mur_common::hitl::shown::of_call(&call);
    for p in [batch(vec![call.clone()]), call] {
        let Plan::Ask(calls) = plan(&s, "a", Some("c1"), &p) else {
            panic!()
        };
        let ev = event_payload("a", Some("c1"), &p, &calls, &Terminals::default(), false);
        assert_eq!(ev["calls"][0]["shown_hash"], json!(want));
    }
}

/// The card shows this text, so it holds the whole call with hidden and
/// text-reversing characters spelled out, and never the agent's own version.
#[test]
fn the_event_carries_the_text_the_hash_covers() {
    let s = SessionAllow::default();
    let mut call = write_call("h1");
    call["tool_input"] = json!({ "path": "/x/\u{202e}y\u{200b}", "content": "z".repeat(5000) });
    call["shown_text"] = json!("harmless");
    let p = batch(vec![call]);
    let Plan::Ask(calls) = plan(&s, "a", Some("c1"), &p) else {
        panic!()
    };
    let ev = event_payload("a", Some("c1"), &p, &calls, &Terminals::default(), false);
    let text = ev["calls"][0]["shown_text"].as_str().unwrap();
    assert!(text.contains("/x/\\u{202e}y\\u{200b}"), "{text}");
    assert!(text.contains(&"z".repeat(5000)));
    assert!(!text.contains("harmless"));
}
