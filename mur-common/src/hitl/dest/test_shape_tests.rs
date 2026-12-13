//! `test` / `[` beside an opaque value, wherever bash meets it.
//!
//! `test -v 'arr[x]'` evaluates `x` as an array index in bash 4.2+ with no
//! `$` on the line, so an opaque `x` holding `a[$(cmd)]` runs `cmd`. The
//! shape rule in `shell_flow` covers a literal, unquoted `test` head written
//! outside any `$(…)`. These are the other ways bash reaches the same builtin:
//! a quoted head, a head supplied by a visible variable, and a `$(…)` body,
//! which inherits the opaque names of the line that runs it.

use super::*;

fn scope(cmd: &str) -> Option<String> {
    classify_bash(cmd).map(|s| s.key())
}

#[test]
fn test_reached_any_other_way_is_held_to_the_shape() {
    for cmd in [
        // Quoted head: bash still runs the builtin.
        r#"x=$(cat f); 'test' -v 'arr[x]'"#,
        r#"x=$(cat f); "[" -v 'arr[x]' ]"#,
        r#"x=$(cat f); te''st -v 'arr[x]'"#,
        // Head supplied by a visible name.
        r#"x=$(cat f); t=test; $t -v 'arr[x]'"#,
        r#"x=$(cat f); for t in test; do "$t" -v 'arr[x]'; done"#,
        r#"x=$(cat f); for t in '['; do $t -v 'arr[x]' ]; done"#,
        // Inside a `$(…)` body, before or after the opaque binding.
        r#"x=$(cat f); y=$(test -v 'arr[x]'); echo "$y""#,
        r#"for i in 1 2; do y=$(test -v 'arr[x]'); x=$(cat f); echo "$y"; done"#,
        r#"x=$(cat f); y=$([ -v 'arr[x]' ]); echo "$y""#,
        r#"x=$(cat f); y=$(test 'arr[x]' -eq 1); echo "$y""#,
    ] {
        assert_eq!(scope(cmd), None, "cmd: {cmd}");
    }
}

/// A visible value expanded unquoted is word-split and globbed by bash, so
/// it can hand `test` more arguments than the written shape counts:
/// `test -n a -o -v arr[x]`. The shape is checked on expanded words, and an
/// unquoted one that bash would split or glob is not one operand.
#[test]
fn an_expanded_operand_that_splits_is_not_one_operand() {
    for cmd in [
        r#"x=$(cat f); t=test; for y in 'a -o -v arr[x]'; do $t -n $y; done"#,
        r#"x=$(cat f); for t in test; do for y in 'a*'; do $t -n $y; done; done"#,
    ] {
        assert_eq!(scope(cmd), None, "cmd: {cmd}");
    }
}

/// The fix refuses forms, not every `test`: the proved shapes stay reads.
#[test]
fn proved_shapes_stay_in_the_read_lane() {
    for cmd in [
        r#"x=$(cat f); test -n "$x""#,
        r#"x=$(cat f); [ "$x" = ok ]"#,
        r#"x=$(cat f); t=test; $t -n a"#,
        r#"x=$(cat f); for t in test; do "$t" a = b; done"#,
        r#"x=$(cat f); y=$(test -n a); echo "$y""#,
        r#"t=test; $t -v 'arr[x]'"#,
        r#"'test' -v 'arr[x]'"#,
    ] {
        assert_eq!(scope(cmd).as_deref(), Some("local:ro"), "cmd: {cmd}");
    }
}
