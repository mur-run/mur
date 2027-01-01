//! `find … -delete` removes files for good, so it asks like `rm` does.

use super::classify_with_trigger;
use crate::hitl::RiskTier;

fn judge(cmd: &str) -> (RiskTier, Option<String>) {
    classify_with_trigger("bash", Some(&serde_json::json!({ "command": cmd })))
}

#[test]
fn a_find_that_deletes_asks() {
    for cmd in [
        "find . -delete",
        "find -delete",
        "/usr/bin/find . -name '*.o' -delete",
        "gfind . -type d -empty -delete",
        "find . -name x -delete 2>&1 | tail -3",
        "cd /r && find . -delete",
        "find . \\( -name a -o -name b \\) -delete",
        "find . -exec cp {} b \\; -delete",
        "find . -del\"\"ete",
        "D=-delete; find . $D",
        "F=find; $F . -delete",
        "for d in a b; do find $d -delete; done",
        "bash -c 'find . -delete'",
    ] {
        assert!(judge(cmd).0 >= RiskTier::Destructive, "{cmd}");
    }
    let (_, trigger) = judge("find . -delete");
    assert_eq!(trigger.as_deref(), Some("find -delete"));
}

#[test]
fn other_uses_of_the_words_do_not_ask() {
    for cmd in [
        "find . -name '*.rs'",
        "find . -name delete",
        "find . -exec touch {} +",
        "find . -name x > list",
        "grep -c -- -delete f",
        "make -delete",
    ] {
        assert!(judge(cmd).0 < RiskTier::Destructive, "{cmd}");
    }
}
