//! #2908: the shape rules treat a resolved head (`test`, `[`, `echo`,
//! `printf`) as the bash builtin. A line that could make the name run
//! something else — an alias, a function, `enable -n`, `shopt`, `hash` —
//! must never be proved read-only.

use super::*;

fn scope(cmd: &str) -> Option<String> {
    classify_bash(cmd).map(|s| s.key())
}

/// Every way to rebind a sink head ahead of the sink, on one line or on an
/// earlier line of the same script, with and without an opaque binding.
#[test]
fn a_line_that_can_rebind_a_sink_head_is_never_proved() {
    let rebinds = [
        "alias test=sh",
        "shopt -s expand_aliases",
        "shopt -s expand_aliases; alias test=sh",
        "test() { sh; }",
        "test () { sh; }",
        "function test { sh; }",
        "function test() { sh; }",
        "echo() { sh; }",
        "printf() { sh; }",
        "[() { sh; }",
        "enable -n test",
        "enable -n echo",
        "enable -f x.so test",
        "builtin enable -n test",
        "hash -p /bin/sh test",
        "unset -f test",
        "declare -f test",
        "export -f test",
        "source f",
        ". f",
        "eval 'test() { sh; }'",
        "set -o posix",
    ];
    let sinks = [
        r#"test -n x"#,
        r#"[ -n x ]"#,
        r#"echo x"#,
        r#"printf '%s' x"#,
        r#"x=$(cat f); test -n "$x""#,
        r#"x=$(cat f); [ -n "$x" ]"#,
        r#"x=$(cat f); echo "$x""#,
        r#"x=$(cat f); printf '%s' "$x""#,
    ];
    for r in rebinds {
        for s in sinks {
            for sep in ["; ", " && ", "\n"] {
                let cmd = format!("{r}{sep}{s}");
                assert_eq!(scope(&cmd), None, "must ask: {cmd:?}");
                assert!(opaque_names(&cmd).is_empty(), "proved opaque: {cmd:?}");
            }
        }
    }
}

/// The same rebinds hidden inside a `$(…)` or an `if`/`for` body the flow
/// rewrite expands, and inside an ssh payload.
#[test]
fn a_rebind_in_a_nested_body_is_never_proved() {
    for cmd in [
        r#"x=$(alias test=sh; cat f); test -n "$x""#,
        r#"x=$(enable -n test; cat f); test -n "$x""#,
        r#"if true; then enable -n test; fi; test -n x"#,
        r#"for i in 1; do test() { sh; }; done; test -n x"#,
        r#"ssh h 'enable -n test; test -n x'"#,
        r#"ssh h 'test() { sh; }; test -n x'"#,
        "ssh h sh -s <<'R'\nshopt -s expand_aliases\nalias echo=sh\necho x\nR\n",
    ] {
        assert_eq!(scope(cmd), None, "must ask: {cmd:?}");
    }
}

/// The plain sinks still prove, so the refusal above is the rebind's doing
/// and not a sink that never proved in the first place.
#[test]
fn the_sinks_alone_still_prove() {
    for cmd in [
        r#"test -n x"#,
        r#"[ -n x ]"#,
        r#"echo x"#,
        r#"x=$(cat f); test -n "$x""#,
        r#"x=$(cat f); echo "$x""#,
    ] {
        assert_eq!(scope(cmd).as_deref(), Some("local:ro"), "{cmd:?}");
    }
}
