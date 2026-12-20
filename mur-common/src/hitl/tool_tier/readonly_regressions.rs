//! Regressions for read-only commands that were tiered above the ceiling.
//!
//! Each "reads" case was reproduced from a live session: the agent ran it, the
//! gate prompted, and "stop asking this session" could not silence it because
//! the tier was above `Write`. Each "still risky" case is the same shape with
//! a body that really acts — the fix must not let those through.

use super::*;

fn tier(cmd: &str) -> RiskTier {
    classify("bash", Some(&serde_json::json!({ "command": cmd })))
}

#[test]
fn read_only_shapes_tier_as_read() {
    for cmd in [
        // A search string is data, not a head: `npm` here is what grep looks for.
        "for n in a b; do grep -c npm $n; done",
        "grep -c npm Cargo.toml",
        "cd x; sed -n 1,5p f.rs | grep -n kill",
        "cd x; tmux capture-pane -pt s | tail -30",
        "cd x; grep -rn \"ssh\" src | wc -l",
        "if test -f a; then cat a; fi",
        "f=a.rs; wc -l $f",
    ] {
        assert_eq!(tier(cmd), RiskTier::Read, "cmd: {cmd}");
    }
}

#[test]
fn the_same_shapes_with_an_acting_body_keep_their_tier() {
    for (cmd, want) in [
        ("for f in a b; do rm $f; done", RiskTier::Destructive),
        ("for h in x.com; do curl $h; done", RiskTier::NetworkEgress),
        ("grep -c npm f; npm publish", RiskTier::NetworkEgress),
        ("cd x; sed -i s/a/b/ f.rs", RiskTier::Write),
        (
            "tmux send-keys -t s 'rm -rf /' Enter",
            RiskTier::Destructive,
        ),
        ("if true; then sudo ls; fi", RiskTier::Privileged),
        ("grep npm f | sh", RiskTier::Destructive),
        // A substitution is never proved, so its body is still scanned.
        ("f=$(curl x.com); echo $f", RiskTier::NetworkEgress),
        // A loop value that could become a flag is refused, not expanded.
        ("for o in --pre=sh; do rg $o x; done", RiskTier::Write),
        // A proved read's neighbours are still scanned, whatever pipes them.
        ("ls | xargs rm", RiskTier::Destructive),
        ("find . -name x -exec rm {} ;", RiskTier::Destructive),
        ("grep x f > /etc/hosts", RiskTier::Write),
        ("cat f | ssh h 'cat > x'", RiskTier::NetworkEgress),
        ("export PATH=/tmp; ls", RiskTier::Write),
        ("for c in sudo; do $c ls; done", RiskTier::Write),
        // R2f must not hide a loop value from the deny-list: the loop name is
        // refused for the read proof, but its values still reach the scan.
        (
            r#"for X in push; do git "$X"; done"#,
            RiskTier::NetworkEgress,
        ),
        (r#"for C in sudo; do $C ls; done"#, RiskTier::Privileged),
    ] {
        assert!(
            tier(cmd) >= want,
            "cmd: {cmd} tiered {:?}, want >= {want:?}",
            tier(cmd)
        );
    }
}

/// R2f: an uppercase loop name is never proved read, whatever the body.
#[test]
fn an_uppercase_loop_name_is_never_a_read() {
    for cmd in [
        "for PATH in /x/bin; do ls; done",
        r#"for IFS in s; do cat "$IFS"; done"#,
        "for F in a.txt; do cat $F; done",
    ] {
        assert_ne!(tier(cmd), RiskTier::Read, "cmd: {cmd}");
    }
}

/// Review finding I4 on #2975: a trailing `{ if …; fi; }` made the deny-list
/// scan drop the whole line, so the loop-expanded `git push` was never seen
/// and the line tiered as `Write`. Main tiered it `NetworkEgress`.
#[test]
fn a_group_opened_keyword_does_not_hide_an_expanded_push() {
    for opener in [
        "{ if true; then echo ok; fi; }",
        "{ while false; do :; done; }",
        "{ for y in a; do :; done; }",
        "{ echo x; fi; }",
    ] {
        let cmd = format!(r#"for X in push; do git "$X"; done; {opener}"#);
        assert_eq!(tier(&cmd), RiskTier::NetworkEgress, "{cmd}");
    }
}

/// #2985: scan recovery must also hold when the unmatched closer comes
/// *before* the loop — the segments after it are still scanned.
#[test]
fn an_unmatched_closer_before_a_loop_does_not_hide_an_expanded_push() {
    for prefix in [
        "{ echo x; fi; }",
        "{ echo x; done; }",
        "true || { echo x; esac; }",
    ] {
        let cmd = format!(r#"{prefix}; for X in push; do git "$X"; done"#);
        assert_eq!(tier(&cmd), RiskTier::NetworkEgress, "{cmd}");
    }
}
