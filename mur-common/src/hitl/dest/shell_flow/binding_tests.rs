//! A value stands for `$x` only where bash surely has it.

use crate::hitl::dest::classify_bash;

/// These tests are about the read proof only. A command that is not proved a
/// read gets its tier from the deny-lists, and that may be `Write`, which does
/// not ask.
fn reads(cmd: &str) -> bool {
    classify_bash(cmd).is_some()
}

#[test]
fn a_value_bound_before_the_command_is_used() {
    for c in [
        "x=echo; $x hi",
        "x=a && cat $x",
        "for f in a b; do sed -n 1,5p \"$f\"; done",
        "for n in 1 2; do gh pr view \"$n\" --json state; done",
        "if true; then x=a; cat \"$x\"; fi",
        "x=view; gh pr \"$x\" 1",
    ] {
        assert!(reads(c), "should read: {c}");
    }
}

#[test]
fn a_command_that_runs_before_or_without_the_binding_is_not_a_read() {
    for c in [
        "$x rm -rf y; x=echo",
        "gh pr $x merge 1; x=view",
        "sed -n $x '1e sudo id' f; x=1p",
        "true || x=view; gh pr \"$x\" 1",
        "x=view | true; gh pr \"$x\" 1",
        "if false; then x=view; fi; gh pr \"$x\" 1",
        "if true; then x=view; else gh pr \"$x\" 1; fi",
        "for x in; do true; done; gh pr \"$x\" 1",
        "_=view; echo merge; gh pr $_ 1",
        "echo secrets; kubectl get \"$_\" -o yaml",
    ] {
        assert!(!reads(c), "not a read: {c}");
    }
}

#[test]
fn a_value_another_command_may_change_is_not_a_read() {
    for c in [
        "x=view; x=\"merge\"; gh pr $x 1",
        "x=view; declare x=merge; gh pr \"$x\" 1",
        "x=repos/o/r; declare x=-XDELETE; gh api \"$x\" repos/o/r",
        "for x in echo; do unset x; $x rm -rf y; done",
        "x=view; read x; gh pr \"$x\" 1",
        "x=view; . ./f; gh pr \"$x\" 1",
    ] {
        assert!(!reads(c), "not a read: {c}");
    }
}

#[test]
fn a_value_is_judged_as_the_words_bash_makes_of_it() {
    for c in [
        "x='HEAD --output=f'; git log $x",
        "x='pat --pre=sh'; rg $x f",
        "for x in 'merge 1'; do gh pr $x; done",
        "t=te; u=st; \"$t\"\"$u\" -n foo",
        "for p in '1e sudo id'; do sed -n \"1p;$p\" f; done",
        "for p in 'x/e sudo id;/y'; do sed -n \"/$p/p\" f; done",
        "X=secrets; kubectl get \"$X\" -o yaml",
        "find . -del\"\"ete",
        "rg --p\"re\"=sh pat",
        "rg pat *",
    ] {
        assert!(!reads(c), "not a read: {c}");
    }
}
