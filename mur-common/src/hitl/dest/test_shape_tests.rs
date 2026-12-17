//! `test` / `[` beside an opaque value, wherever bash meets it.
//!
//! `test -v 'arr[x]'` evaluates `x` as an array index in bash 4.2+ with no
//! `$` on the line, so an opaque `x` holding `a[$(cmd)]` runs `cmd`. The
//! shape rule in `shell_flow` covers a literal, unquoted `test` head written
//! outside any `$(…)`. These are the other ways bash reaches the same builtin:
//! a quoted head, a head supplied by a visible variable, and a `$(…)` body,
//! which inherits the opaque names of the line that runs it.

use super::bash_gate::bash_or_skip;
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

/// Over-hold of an expanded `test` / `[` head beside an opaque operand,
/// reported on #2855 (#2881); the two tests that cite it are its
/// regression guard.
const OVER_HOLD: &str = "expanded head beside an opaque operand is over-held, \
    see https://github.com/mur-run/mur/issues/2881";

// `{a}` is replaced by the argument list; each template prints one count.
const TEMPLATES: &[(&str, &str)] = &[
    ("quoted test", "'test' {a}"),
    ("quoted [", r#""[" {a} ]"#),
    ("split head", "te''st {a}"),
    ("visible name", "t=test; $t {a}"),
    ("loop head", r#"for t in test; do "$t" {a}; done"#),
    ("loop [", "for t in '['; do \"$t\" {a} ]; done"),
    ("subst body", r#"y=$(test {a}); echo "$y""#),
    ("subst [", r#"y=$([ {a} ]); echo "$y""#),
];
const OPERANDS: &[&str] = &[
    r#""$x""#,
    r#""${x}""#,
    "a",
    "''",
    r#""a b""#,
    "'a -o -v *'",
    "$x",
    "*",
    "~",
    r#""$x"''"#,
    "$y",
    r#""$y""#,
];

/// Operators of the proved shapes: `OP X` and `X OP Y`. Every template must
/// accept at least one line for each, see
/// `every_expanded_template_accepts_its_proved_shapes`.
const UNARY_OPS: &[&str] = &["-n", "-z"];
const BINARY_OPS: &[&str] = &["=", "!="];

/// The operators the coverage check insists on, written out independently of
/// `UNARY_OPS` / `BINARY_OPS`: dropping one from the generator lists must
/// fail `every_expanded_template_accepts_its_proved_shapes`, not quietly
/// shrink what it checks.
const REQUIRED_OPS: &[&str] = &["-n", "-z", "=", "!="];

/// One expanded-head line: template label, operator, full command, the
/// arguments spliced into the template, and the count bash must hand the
/// builtin.
type Case = (&'static str, &'static str, String, String, usize);

/// Every expanded-head case, kept to the lines the classifier accepts as a
/// read.
fn accepted_expanded_cases() -> Vec<Case> {
    let mut cases: Vec<Case> = Vec::new();
    for (label, tpl) in TEMPLATES {
        for a in OPERANDS {
            for op in UNARY_OPS {
                let args = format!("{op} {a}");
                cases.push((
                    label,
                    op,
                    format!("x=$(cat f); {}", tpl.replace("{a}", &args)),
                    args,
                    2,
                ));
            }
            for op in BINARY_OPS {
                for b in OPERANDS {
                    let args = format!("{a} {op} {b}");
                    cases.push((
                        label,
                        op,
                        format!("x=$(cat f); {}", tpl.replace("{a}", &args)),
                        args,
                        3,
                    ));
                }
            }
        }
    }
    cases
        .into_iter()
        .filter(|(_, _, cmd, _, _)| scope(cmd).as_deref() == Some("local:ro"))
        .collect()
}

/// Every way of reaching the builtin that `expand` checks (quoted head, head
/// from a visible name or a loop, a `$(…)` body), run in a real bash with
/// `test` / `[` replaced by an argument counter. An accepted line must hand
/// the builtin exactly the arguments the shape counted, whatever the
/// substitution prints; this is the post-expansion half of
/// `every_accepted_test_shape_is_the_argument_count_bash_runs` in `tests.rs`.
/// Soundness only: how many lines each template accepts is
/// `every_expanded_template_accepts_its_proved_shapes`.
#[test]
#[cfg_attr(
    mur_no_bash,
    ignore = "no usable bash on PATH; see hitl/dest/bash_gate.rs"
)]
fn every_accepted_expanded_test_is_the_argument_count_bash_runs() {
    use std::process::Command;
    if !bash_or_skip("the expanded-head differential") {
        return;
    }
    let accepted = accepted_expanded_cases();
    assert!(!accepted.is_empty(), "the differential compared nothing");
    eprintln!(
        "expanded-head differential: {} accepted lines",
        accepted.len()
    );
    // Checked on the spliced arguments only: the `subst` templates print
    // `"$y"` themselves. `'a -o -v *'` is a quoted literal, one argument, so
    // it is not here, nor is `~` (tilde expansion is never split); the
    // unquoted `$x` / `$y` and the glob are.
    for hostile in [" $x ", " $y ", " * "] {
        assert!(
            accepted
                .iter()
                .all(|(_, _, _, args, _)| !format!(" {args} ").contains(hostile)),
            "accepted an operand that is not provably one argument: {hostile}"
        );
    }
    let prelude = "function test { echo $#; }; function [ { echo $(($# - 1)); }; \
                   cat() { printf '%s' \"$H\"; }; y='a -o -v *'";
    let body: Vec<&str> = accepted
        .iter()
        .map(|(_, _, cmd, _, _)| cmd.as_str())
        .collect();
    let script = format!("{prelude}\n{}\n", body.join("\n"));
    let want: Vec<String> = accepted
        .iter()
        .map(|(_, _, _, _, n)| n.to_string())
        .collect();
    for out in ["a -o -v *", "", "-v", "! = (", "a[$(echo hi)]", "-n"] {
        let run = Command::new("bash")
            .args(["-c", &script])
            .env("H", out)
            .output()
            .expect("bash runs");
        assert!(run.status.success(), "bash failed: {run:?}");
        let got: Vec<&str> = std::str::from_utf8(&run.stdout).unwrap().lines().collect();
        for ((_, _, cmd, _, _), (g, w)) in accepted.iter().zip(got.iter().zip(&want)) {
            assert_eq!(g, w, "output {out:?}: argument count differs for {cmd}");
        }
        assert_eq!(got.len(), want.len(), "output {out:?}: a line did not run");
    }
}

/// Known limitation, not the desired behaviour: a `$(…)` body cannot see
/// which names the line around it made opaque, so every `test` inside one
/// is held to the shape, even with nothing opaque anywhere. Pinned so that
/// lifting it is a decision; whoever narrows the hold flips the first loop
/// to `Some("local:ro")`. The same command outside a substitution stays a
/// read.
#[test]
fn known_limitation_a_test_inside_a_substitution_is_held() {
    for cmd in [
        r#"y=$(test -f README.md); echo "$y""#,
        r#"y=$([ -d src ]); echo "$y""#,
        r#"y=$(test 1 -lt 2); echo "$y""#,
    ] {
        assert_eq!(scope(cmd), None, "cmd: {cmd}");
    }
    for cmd in ["test -f README.md", "[ -d src ]", "test 1 -lt 2"] {
        assert_eq!(scope(cmd).as_deref(), Some("local:ro"), "cmd: {cmd}");
    }
}

/// Coverage half of the differential: each template accepts every proved
/// shape, so the soundness check above is not vacuous for any (template,
/// operator) pair. A count threshold would let a template lose a whole
/// operator and still pass; this names the pair that went missing.
#[test]
fn every_expanded_template_accepts_its_proved_shapes() {
    let accepted = accepted_expanded_cases();
    let mut missing = Vec::new();
    for (label, _) in TEMPLATES {
        for op in REQUIRED_OPS {
            if !accepted.iter().any(|(l, o, ..)| l == label && o == op) {
                missing.push(format!("`{label}` × `{op}`"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "no accepted line for: {}; {OVER_HOLD}",
        missing.join(", ")
    );
}

/// A quoted or expanded head with an opaque operand in a proved shape is
/// still a read: the fix refuses forms, not heads.
#[test]
fn an_expanded_head_with_an_opaque_operand_in_shape_is_a_read() {
    for cmd in [
        r#"x=$(cat f); 'test' -n "$x""#,
        r#"x=$(cat f); "[" "$x" = ok ]"#,
        r#"x=$(cat f); "test" "${x}" != b"#,
        r#"x=$(cat f); t=test; $t -z "$x""#,
        r#"x=$(cat f); for t in '['; do "$t" a = "$x" ]; done"#,
    ] {
        assert_eq!(
            scope(cmd).as_deref(),
            Some("local:ro"),
            "cmd: {cmd}; {OVER_HOLD}"
        );
    }
}

/// A head is resolved only from a binding the line cannot change under it:
/// a rebound, unset, appended or read-into name, a `declare`, or a line that
/// binds `IFS` (which can split the unquoted head) stays held.
#[test]
fn an_expanded_head_bash_may_not_run_as_written_asks() {
    for cmd in [
        r#"x=$(cat f); t=test; t=rm; $t "$x""#,
        r#"x=$(cat f); t=test; unset t; $t -n "$x""#,
        r#"x=$(cat f); t=test; t+=x; $t -n "$x""#,
        r#"x=$(cat f); t=test; read t; $t -n "$x""#,
        r#"x=$(cat f); declare t=test; $t -n "$x""#,
        r#"x=$(cat f); IFS=s; t=test; $t -n "$x""#,
        r#"x=$(cat f); export IFS=t; t=test; $t -n "$x""#,
        r#"x=$(cat f); for IFS in s; do t=test; $t -n "$x"; done"#,
    ] {
        assert_eq!(scope(cmd), None, "cmd: {cmd}");
    }
}

/// Edges the shape rule refuses on purpose, conservatively: a quoted
/// operator or closing `]` (bash would accept both), a `test` two
/// substitutions deep, and an opaque name bound inside a loop body.
#[test]
fn quoted_operators_nesting_and_loop_bound_names_ask() {
    for cmd in [
        r#"x=$(cat f); test '-n' "$x""#,
        r#"x=$(cat f); test "$x" '=' a"#,
        r#"x=$(cat f); [ a = "$x" ']'"#,
        r#"x=$(cat f); 'test' "-z" "$x""#,
        r#"y=$(echo $(test -v 'arr[x]')); echo "$y""#,
        r#"for i in 1; do x=$(cat f); done; test -v 'arr[x]'"#,
        r#"for i in 1; do x=$(cat f); done; 'test' -v 'arr[x]'"#,
    ] {
        assert_eq!(scope(cmd), None, "cmd: {cmd}");
    }
}

/// A head that only LOOKS like `$t` once quotes are stripped is not `$t`.
/// `'$t'` runs a command literally named `$t`, `\$t` likewise, and `$t""`
/// on a line binding `IFS` runs whatever the split leaves (`te` for `test`
/// split on `s`). None of them is the `test` builtin, so none may be scoped
/// as it, with or without an opaque value beside it.
#[test]
fn quoted_or_split_head_is_not_the_bound_value() {
    for cmd in [
        r#"t=test; '$t' -n foo"#,
        r#"t=test; \$t -n foo"#,
        r#"for IFS in s; do t=test; $t"" -n foo; done"#,
        r#"x=$(cat f); t=test; '$t' -n "$x""#,
        r#"x=$(cat f); t=test; \$t -n "$x""#,
        r#"x=$(cat f); for IFS in s; do t=test; $t"" -n "$x"; done"#,
        r#"t=test; "$t"x -n foo"#,
        r#"t=te; u=st; "$t""$u" -n foo"#,
    ] {
        assert_eq!(scope(cmd), None, "cmd: {cmd}");
    }
}

/// The plain forms still resolve: one whole reference, bare or in double
/// quotes, to a visible binding.
#[test]
fn whole_reference_head_still_resolves() {
    for cmd in [
        r#"t=test; $t -n foo"#,
        r#"t=test; "$t" -n foo"#,
        r#"t=test; "${t}" -n foo"#,
        r#"x=$(cat f); t=test; "$t" -n "$x""#,
    ] {
        assert_eq!(scope(cmd).as_deref(), Some("local:ro"), "cmd: {cmd}");
    }
}

/// R2f (approval-friction spec §4.7): a loop name follows the assignment
/// rule. `for PATH in /x/bin; do ls; done` runs the `ls` bash finds in
/// `/x/bin`, and `for IFS in s` changes how every unquoted word splits.
#[test]
fn an_uppercase_loop_name_is_not_a_binding() {
    for cmd in [
        "for PATH in /x/bin; do ls; done",
        "for HOME in /x; do git status; done",
        r#"for IFS in s; do t=test; "$t" -n foo; done"#,
        r#"x=$(cat f); for IFS in s; do t=test; "$t" -n "$x"; done"#,
    ] {
        assert_eq!(scope(cmd), None, "cmd: {cmd}");
    }
}
