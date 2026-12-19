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
