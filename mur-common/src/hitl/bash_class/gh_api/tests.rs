use crate::hitl::bash_class::is_readonly_bash;
use crate::hitl::dest::classify_bash;

/// Judged by both entry points: the raw line and the parsed one.
fn reads(cmd: &str) -> bool {
    let (raw, parsed) = (is_readonly_bash(cmd), classify_bash(cmd).is_some());
    assert!(!raw || parsed, "the two entry points disagree: {cmd}");
    parsed
}

#[test]
fn a_get_is_a_read() {
    for c in [
        "gh api repos/o/r",
        "gh api -i repos/o/r",
        "gh api --paginate --slurp repos/o/r/issues",
        "gh api repos/o/r --jq '.a | .b'",
        "gh api repos/o/r -q.a",
        "gh api repos/o/r -q=.a",
        "gh api -iq .a repos/o/r",
        "gh api --cache=1h repos/o/r",
        "gh api -H 'Accept: application/vnd.github+json' repos/o/r",
        "gh api --header=X-GitHub-Api-Version:2022-11-28 repos/o/r",
        "r=o/r; gh api \"repos/$r\"",
        "gh api \"repos/$R\"",
    ] {
        assert!(reads(c), "should read: {c}");
    }
}

#[test]
fn a_write_asks_however_the_flag_is_spelled() {
    for c in [
        "gh api -XDELETE repos/o/r",
        "gh api -iXDELETE repos/o/r",
        "gh api -iX DELETE repos/o/r",
        "gh api --method=DELETE repos/o/r",
        "gh api -ifbody=hi repos/o/r/issues/1/comments",
        "gh api -iFbody=@x repos/o/r/issues/1/comments",
        "gh api --raw-field a=b repos/o/r",
        "gh api --input body.json repos/o/r",
        "gh api \"-XDELETE\" repos/o/r",
        "gh api -'X'DELETE repos/o/r",
        "gh api -H 'X-HTTP-Method-Override: DELETE' repos/o/r",
        "gh api --some-new-flag repos/o/r",
        "gh api repos/o/r -- -XDELETE",
        "gh api repos/o/r extra",
        "gh api graphql",
        "gh api --jq .a graphql",
        "gh api",
        "gh api -",
        "gh api --jq",
    ] {
        assert!(!reads(c), "must ask: {c}");
    }
}

#[test]
fn a_flag_brought_in_by_the_shell_asks() {
    for c in [
        "x=-XDELETE; gh api \"$x\" repos/o/r",
        "gh api \"$X\" repos/o/r",
        "x=XDELETE; gh api \"-i$x\" repos/o/r",
        "x='repos/o/r -XDELETE'; gh api $x",
        "gh api repos/o/r *",
        "gh api \"graph$X\"",
        "x=graphql; gh api \"$x\"",
    ] {
        assert!(!reads(c), "must ask: {c}");
    }
}
