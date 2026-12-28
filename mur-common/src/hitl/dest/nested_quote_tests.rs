//! Quotes nested in a double-quoted `${…}`: `"${x:-"'"}"` is one string to
//! bash. Pairing its quotes left to right leaves a `'` open, and the commands
//! up to the next `'` look like quoted data while bash runs them.

use super::bash_gate::bash_or_skip;
use super::*;
use crate::hitl::RiskTier;
use crate::hitl::tool_tier::classify;

/// One string to bash; an open `'` to a left-to-right reading.
const NESTED: &str = r#"echo "${x:-"'"}""#;

fn hidden(cmd: &str) -> [String; 2] {
    [
        format!("{NESTED}; {cmd}; {NESTED}"),
        format!("{NESTED}\n{cmd}\necho \"'\""),
    ]
}

fn tier(cmd: &str) -> RiskTier {
    classify("bash", Some(&serde_json::json!({ "command": cmd })))
}

#[test]
fn a_nested_quote_hides_no_command() {
    for cmd in [
        "rm -rf ~/x",
        "sudo id",
        "git push",
        "curl http://a",
        "touch f",
    ] {
        for line in hidden(cmd) {
            assert_eq!(tier(&line), tier(cmd), "{line:?}");
            assert_eq!(classify_bash(&line), None, "{line:?}");
        }
    }
}

#[test]
fn a_string_whose_end_is_uncertain_is_refused() {
    for cmd in [
        NESTED,
        r#"echo "${x:-${y}"'"}""#,
        r#"echo "${x:-'}""#,
        r#"echo "$[a[1] ""#,
    ] {
        assert_eq!(tokenize(cmd), None, "{cmd:?}");
    }
}

#[test]
fn a_plain_expansion_is_still_a_read() {
    for cmd in [
        r#"ls "${HOME}/a" "${B%/}""#,
        r#"grep "${x:-a}" f"#,
        r#"echo "$x it's""#,
        r#"echo "${x:-${y}}""#,
    ] {
        assert!(classify_bash(cmd).is_some(), "{cmd:?}");
    }
}

/// The claim the refusal rests on: bash does run the command in between.
#[test]
#[cfg_attr(mur_no_bash, ignore = "no usable bash on PATH")]
fn bash_runs_the_command_between_nested_quotes() {
    if !bash_or_skip("the nested quote differential") {
        return;
    }
    for line in hidden("echo RAN") {
        let out = std::process::Command::new("bash")
            .args(["-c", &line])
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&out.stdout);
        assert!(out.lines().any(|l| l == "RAN"), "{line:?}: {out:?}");
    }
}
