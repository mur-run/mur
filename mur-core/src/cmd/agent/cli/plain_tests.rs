//! What plain mode prints before it asks, and when an answer is lost.

use super::*;
use serde_json::json;

#[test]
fn a_plain_prompt_shows_the_whole_call() {
    let command = format!(
        "echo {}; rm -rf ./x; echo {}",
        "a".repeat(400),
        "b".repeat(400)
    );
    let text = stream::call_text(&json!({
        "tool_name": "bash",
        "tool_input": { "command": command, "cwd": "/srv" },
    }));
    assert!(text.contains(&command), "{text}");
    assert!(text.contains("tool_input.cwd: /srv"), "{text}");
}

/// Only the first of several calls used to be asked about; the rest hung
/// until the runtime's timeout denied them.
#[test]
fn every_call_of_a_batch_is_answered_on_its_own_id() {
    let ids = |v: &serde_json::Value| -> Vec<String> {
        stream::gated_calls(v)
            .iter()
            .map(|c| c["hitl_id"].as_str().unwrap().to_string())
            .collect()
    };
    let batch = json!({
        "hitl_id": "h1",
        "tool_name": "bash",
        "calls": [{ "hitl_id": "h1" }, { "hitl_id": "h2" }, { "hitl_id": "h3" }],
    });
    assert_eq!(ids(&batch), ["h1", "h2", "h3"]);
    // A runtime that predates `calls`, and one that sends it empty.
    assert_eq!(ids(&json!({ "hitl_id": "h1" })), ["h1"]);
    assert_eq!(ids(&json!({ "hitl_id": "h1", "calls": [] })), ["h1"]);
}

#[test]
fn a_stale_runtime_is_reported_with_its_fix() {
    let err = "agent 'qa' is running a stale runtime (proto 9, build x); \
               Run 'mur agent restart qa' to apply the installed runtime.";
    let note = undelivered_note("bash", err);
    assert!(note.contains("failed to deliver"), "{note}");
    assert!(note.contains("mur agent restart qa"), "{note}");
}

#[test]
fn an_answer_given_elsewhere_is_not_called_a_failure() {
    let err = r#"agent 'qa' returned error: {"code":-32014,"message":"approval already answered: approved"}"#;
    let note = undelivered_note("bash", err);
    assert!(note.contains("approved in another session"), "{note}");
    assert!(!note.contains("failed"), "{note}");
}

fn notes(cmd: &str) -> Vec<String> {
    let input = json!({ "command": cmd });
    let tier = tool_tier::effective_tier("bash", Some(&input), None);
    terminal_notes("bash", &input, &Terminals::default(), tier)
}

#[test]
fn a_start_or_chain_says_what_always_covers_without_repeating_the_command() {
    for cmd in [
        "mur pty start p -- ssh u@h 'ls -la'",
        "mur pty send p-9f31c2ab ls Enter && mur pty wait p-9f31c2ab",
    ] {
        let lines = notes(cmd);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("[a] = "), "{lines:?}");
    }
}

#[test]
fn a_start_that_may_change_the_host_check_is_called_out() {
    let warned = |cmd: &str| notes(cmd).iter().any(|l| l.contains("GIT_SSH_COMMAND"));
    assert!(warned("MUR_HOME=/tmp/m mur pty start p -- ssh u@h"));
    assert!(!warned("mur pty start p -- ssh u@h"));
}

#[test]
fn a_single_send_keeps_its_card_and_other_calls_add_nothing() {
    let lines = notes("mur pty send p-9f31c2ab ls Enter");
    assert_eq!(lines[0], "p-9f31c2ab ▸ ls ⏎");
    assert!(lines[1].starts_with("opened with: "), "{lines:?}");
    assert!(lines.last().unwrap().starts_with("[a] = "), "{lines:?}");
    assert!(notes("cargo test").is_empty());
}
