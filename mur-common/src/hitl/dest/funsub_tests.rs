//! Bash 5.3 runs `${ cmd; }` and `${| cmd; }` as commands, inside double
//! quotes too. The shell that runs the line may be 5.3 whatever this machine
//! has (a remote login shell, say), so the text alone must refuse them.

use super::*;
use crate::hitl::RiskTier;
use crate::hitl::tool_tier::classify;

fn tier(cmd: &str) -> RiskTier {
    classify("bash", Some(&serde_json::json!({ "command": cmd })))
}

fn spellings(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    for open in ["${ ", "${\t", "${\n", "${|", "${| "] {
        out.push(format!("echo \"{open}{cmd}; }}\""));
        out.push(format!("echo {open}{cmd}; }}"));
    }
    out.push(format!("echo \"${{x:-${{ {cmd}; }}}}\""));
    out
}

#[test]
fn a_funsub_is_never_a_read() {
    for cmd in ["touch f", "ls"] {
        for line in spellings(cmd) {
            assert_eq!(tokenize(&line), None, "{line:?}");
            assert_eq!(classify_bash(&line), None, "{line:?}");
            assert_ne!(tier(&line), RiskTier::Read, "{line:?}");
        }
    }
}

#[test]
fn a_funsub_keeps_the_tier_of_its_command() {
    for cmd in ["rm -rf ~/x", "sudo id", "git push", "curl http://a"] {
        for line in spellings(cmd) {
            assert_eq!(tier(&line), tier(cmd), "{line:?}");
        }
    }
}

#[test]
fn a_funsub_sent_over_ssh_is_not_a_remote_read() {
    for cmd in [
        r#"ssh h 'echo "${ touch f; }"'"#,
        r#"ssh h echo '"${|touch f; }"'"#,
        "ssh h sh <<'E'\necho \"${ touch f; }\"\nE\n",
    ] {
        assert_eq!(classify_bash(cmd), None, "{cmd:?}");
    }
}

#[test]
fn text_that_only_looks_like_a_funsub_is_still_a_read() {
    for cmd in [
        "grep '${ x; }' f",
        r#"echo "${x} | ${y}""#,
        r#"echo "${x:- a|b}""#,
        r#"echo "$ { a }""#,
    ] {
        assert!(classify_bash(cmd).is_some(), "{cmd:?}");
    }
}
