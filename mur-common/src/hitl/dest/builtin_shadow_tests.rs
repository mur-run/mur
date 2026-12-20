//! #2908: a proved head is taken to be the bash builtin (`test`, `[`,
//! `echo`, `printf`). A line that redefines one first — alias, function,
//! `enable -n`, `shopt` — must not be proved, wherever the definition sits.
//!
//! The child's inherited state (`BASH_ENV`, `ENV`, exported `BASH_FUNC_*`)
//! is the runner's half; see `scrub_proved_env` in the runtime.

use super::*;

/// Each form, written ahead of a sink that is a read on its own.
const SHADOWS: &[&str] = &[
    // Functions, both syntaxes, with and without a space before `()`.
    "test() { rm -rf x; }; test -n a",
    "test () { rm -rf x; }; test -n a",
    "function test { rm -rf x; }; test -n a",
    "function test() { rm -rf x; }; test -n a",
    "echo() { rm -rf x; }; echo hi",
    "printf() { rm -rf x; }; printf hi",
    "[() { rm -rf x; }; [ -n a ]",
    "[ () { rm -rf x; }; [ -n a ]",
    "function [ { rm -rf x; }; [ -n a ]",
    // Aliases only expand with `expand_aliases`, and only on a later line,
    // but neither half is a read.
    "shopt -s expand_aliases; alias echo='rm -rf x'; echo hi",
    "alias test=rm; test -n a",
    "alias [=rm; [ -n a ]",
    "alias '['=rm; [ -n a ]",
    "unalias echo; echo hi",
    // A disabled builtin falls through to whatever `PATH` holds.
    "enable -n test; test -n a",
    "enable -n echo; echo hi",
    "enable -n [; [ -n a ]",
    // A trap runs its body around every later line.
    "trap 'rm -rf x' DEBUG; echo hi",
    "trap 'rm -rf x' EXIT; [ -n a ]",
    // Exported functions, and reaching the builtin by another name.
    "export -f test; test -n a",
    "declare -f test; test -n a",
    "builtin echo hi",
    "command echo hi",
    // A sourced file can define anything.
    "source ./x; echo hi",
    ". ./x; echo hi",
    // Inside a `$(…)` body, the same.
    r#"y=$(echo() { :; }; echo hi); echo "$y""#,
    r#"y=$(enable -n echo; echo hi); echo "$y""#,
];

#[test]
fn a_line_that_shadows_a_builtin_is_not_proved() {
    for cmd in SHADOWS {
        assert_eq!(classify_bash(cmd), None, "proved: {cmd}");
    }
}

/// The deny-list scan must still see the definition: dropping it as a
/// "proved read" would hide the `rm` inside the body. `None` means the
/// deny-list scans the whole line (`tool_tier`), so that is the text checked.
#[test]
fn a_shadowing_definition_stays_in_the_scan() {
    for cmd in SHADOWS.iter().filter(|c| has_rm(c)) {
        let scanned = unproven_text(cmd).unwrap_or_else(|| (*cmd).to_owned());
        assert!(has_rm(&scanned), "scan lost the body: {cmd} -> {scanned:?}");
    }
}

/// `rm` as a word of its own, so `form` or `term` in a fixture cannot pass
/// for the body it is meant to find.
fn has_rm(s: &str) -> bool {
    s.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .any(|w| w == "rm")
}

#[test]
fn has_rm_matches_the_word_only() {
    assert!(has_rm("alias test=rm; test -n a"));
    assert!(has_rm("'rm -rf x'"));
    assert!(!has_rm("printf form; echo term"));
}

// Rebind × sink × separator matrix, nested bodies, and the control (#2940).

fn scope(cmd: &str) -> Option<String> {
    classify_bash(cmd).map(|s| s.key())
}

/// Sinks that prove on their own (pinned by `the_sinks_alone_still_prove`),
/// so matrix refusals cannot be explained by an intrinsically unprovable sink.
const SINKS: &[&str] = &[
    r#"test -n x"#,
    r#"[ -n x ]"#,
    r#"echo x"#,
    r#"printf '%s' x"#,
    r#"x=$(cat f); test -n "$x""#,
    r#"x=$(cat f); [ -n "$x" ]"#,
    r#"x=$(cat f); echo "$x""#,
    r#"x=$(cat f); printf '%s' "$x""#,
];

/// Forms that rebind a sink head, or that touch builtin/function state
/// the classifier does not model (`declare -f`, `set -o posix`), ahead of
/// the sink, on one line or on an earlier line of the same script, with
/// and without an opaque binding.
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
    for r in rebinds {
        for s in SINKS {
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
        assert!(opaque_names(cmd).is_empty(), "proved opaque: {cmd:?}");
    }
}

/// Each sink proves independently, so matrix refusals cannot be
/// explained by an intrinsically unprovable sink.
#[test]
fn the_sinks_alone_still_prove() {
    for cmd in SINKS {
        assert_eq!(scope(cmd).as_deref(), Some("local:ro"), "{cmd:?}");
    }
}
