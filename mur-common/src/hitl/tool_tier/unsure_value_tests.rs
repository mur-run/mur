//! A value the line may not have set never hides the command it stands in.

use super::*;

fn tier(cmd: &str) -> RiskTier {
    classify("bash", Some(&serde_json::json!({ "command": cmd })))
}

#[test]
fn an_unsure_value_does_not_replace_the_command() {
    for cmd in [
        "git $x push origin y; x=log",
        "true || x=log; git $x push origin y",
        "if false; then x=log; fi; git $x push origin y",
        "for x in log; do unset x; git $x push origin y; done",
        "x=log; declare x=; git $x push origin y",
        "x=view; unset x; gh pr $x merge 1",
        "npm $x publish; x=ls",
        "docker $x push img; x=ps",
        "kubectl $x delete pod p; x=get",
    ] {
        assert_eq!(tier(cmd), RiskTier::NetworkEgress, "{cmd}");
    }
}

#[test]
fn a_command_split_across_a_value_is_seen() {
    for (cmd, want) in [
        (
            "for c in ush; do git p$c origin y; done",
            RiskTier::NetworkEgress,
        ),
        ("c=ush; git \"p$c\" origin y", RiskTier::NetworkEgress),
        ("c=do; su$c id", RiskTier::Privileged),
        ("for c in m; do r$c -rf y; done", RiskTier::Destructive),
    ] {
        assert_eq!(tier(cmd), want, "{cmd}");
    }
}

/// The proof was not widened: these asked before and still do.
#[test]
fn an_unquoted_value_inside_a_word_still_asks() {
    let cmd = "for j in 1 2; do gh api repos/o/r/actions/jobs/$j/logs; done";
    assert_eq!(tier(cmd), RiskTier::NetworkEgress);
}
