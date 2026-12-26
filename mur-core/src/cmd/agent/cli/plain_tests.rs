//! What plain mode prints before it asks about a terminal.

use super::*;

fn prompt(cmd: &str) -> Vec<String> {
    let input = serde_json::json!({ "command": cmd });
    let tier = tool_tier::effective_tier("bash", Some(&input), None);
    terminal_prompt("bash", &input, &Terminals::default(), tier)
}

#[test]
fn a_long_start_or_chain_is_printed_in_full() {
    let long = "x".repeat(600);
    for cmd in [
        format!("mur pty start p -- ssh u@h 'echo {long}; rm -rf /srv/a'"),
        format!("mur pty send p-9f31c2ab '{long}' Enter && mur pty wait p-9f31c2ab"),
    ] {
        let lines = prompt(&cmd);
        assert_eq!(lines[0], cmd);
        assert!(lines.last().unwrap().starts_with("[a] = "), "{lines:?}");
    }
}

#[test]
fn a_start_that_may_change_the_host_check_is_called_out() {
    let warned = |cmd: &str| prompt(cmd).iter().any(|l| l.contains("GIT_SSH_COMMAND"));
    assert!(warned("MUR_HOME=/tmp/m mur pty start p -- ssh u@h"));
    assert!(!warned("mur pty start p -- ssh u@h"));
}

#[test]
fn a_single_send_keeps_its_card_and_other_calls_add_nothing() {
    let lines = prompt("mur pty send p-9f31c2ab ls Enter");
    assert_eq!(lines[0], "p-9f31c2ab ▸ ls ⏎");
    assert!(lines[1].starts_with("opened with: "), "{lines:?}");
    assert!(prompt("cargo test").is_empty());
}
