//! Every way a line can change `IFS` is refused before the IFS guard (#2907).
//!
//! `shell_flow` resolves an unquoted `$t` head or operand only when the line
//! binds no `IFS` (`vars.contains_key("IFS")`). That is sound only if every
//! form that changes `IFS` either lands in `vars` or refuses the line
//! earlier; a form that does neither would let a split value pass for a
//! read-only sink. Each form below is checked in both places the guard
//! sits: a head (`$t -n "$x"`) and an operand (`ls $v`).

use super::bash_gate::bash_or_skip;
use super::*;

fn scope(cmd: &str) -> Option<String> {
    classify_bash(cmd).map(|s| s.key())
}

/// Every form that rebinds or unsets `IFS` without the tracker seeing a
/// plain `IFS=…` / `export IFS=…` / `for IFS in …`.
const UNTRACKED_IFS_FORMS: &[&str] = &[
    "declare IFS=s",
    "declare -x IFS=s",
    "typeset IFS=s",
    "local IFS=s",
    "declare -n r=IFS; r=s",
    "read IFS <<< s",
    "read -r IFS <<< s",
    "read -a IFS <<< s",
    "builtin read IFS <<< s",
    "mapfile IFS < f",
    "readarray IFS < f",
    "printf -v IFS s",
    "printf -v IFS '%s' s",
    "command printf -v IFS s",
    "IFS=s true",
    "let IFS=1",
    "eval IFS=s",
    "export IFS",
    ": ${IFS:=s}",
    ": ${IFS=s}",
    r#": "${IFS:=s}""#,
    r#": "${IFS=s}""#,
    "echo ${IFS:=s}",
    r#"echo "${IFS:=s}""#,
    "unset IFS",
    "unset -v IFS",
    "test -v 'a[IFS=1]'",
    r#"[ -v "a[IFS=1]" ]"#,
    "n=IFS=1; test -v 'a[n]'",
    "k='a[IFS=1]'; test -v \"$k\"",
    // The name spelled through quote removal or computed at run time: a
    // literal `IFS` match cannot see these, so they must be refused for
    // the builtin itself (see `NAME_WRITING_FORMS`).
    r#"declare I\FS=s"#,
    r#"declare "I"FS=s"#,
    r#"declare 'IFS'=s"#,
    r#"declare I''FS=s"#,
    r#"declare "IFS=s""#,
    r#"local "IFS=s""#,
    r#"printf -v I\FS s"#,
    r#"read -r I\FS <<< s"#,
    r#"mapfile "IFS" < f"#,
    r#"let 'IF''S=1'"#,
    r#"eval 'I''FS=s'"#,
    r#"unset I\FS"#,
    r#"n=I; printf -v "${n}FS" s"#,
    r#"n=IFS; read "$n" <<< s"#,
    r#"n=IFS; read $n <<< s"#,
    r#"n=IFS; declare "$n=s""#,
    r#"n=IFS; unset "$n""#,
    "n=IFS; declare -n r=$n; r=s",
    r#"n=IFS; printf -v "$n" s"#,
    r#"n=IFS; eval "$n=s""#,
];

/// Builtins that write a variable *named by an operand*, each with a name
/// that is not `IFS`. They are refused whatever the name is, and that is
/// what keeps the spelled and computed forms above out: no literal `IFS`
/// ever has to be matched. Relaxing any of these to let a harmless name
/// through means the name check must first see through quote removal and
/// refuse any name it cannot resolve; this test fails to force that.
const NAME_WRITING_FORMS: &[&str] = &[
    "declare Q=s",
    r#"declare "Q=s""#,
    "typeset Q=s",
    "local Q=s",
    "declare -n r=Q; r=s",
    "printf -v Q s",
    "read -r Q <<< s",
    "mapfile Q < f",
    "readarray Q < f",
    "let Q=1",
    "eval Q=s",
    "unset Q",
    r#"n=Q; read "$n" <<< s"#,
    r#"n=Q; printf -v "$n" s"#,
];

#[test]
fn name_writing_builtins_are_held_whatever_the_name() {
    for form in NAME_WRITING_FORMS {
        let head = format!(r#"x=$(cat f); {form}; t=test; $t -n "$x""#);
        let op = format!("{form}; v=as; ls $v");
        for cmd in [head, op] {
            assert_eq!(scope(&cmd), None, "cmd: {cmd}");
        }
    }
}

/// Controls: the same lines without the `IFS` form are reads, so a `None`
/// below is the form's doing and not a shape refused for another reason.
#[test]
fn the_lines_without_an_ifs_form_are_reads() {
    for cmd in [r#"x=$(cat f); t=test; $t -n "$x""#, "v=as; ls $v"] {
        assert_eq!(scope(cmd).as_deref(), Some("local:ro"), "cmd: {cmd}");
    }
}

#[test]
fn every_untracked_ifs_form_holds_an_unquoted_head() {
    for form in UNTRACKED_IFS_FORMS {
        let cmd = format!(r#"x=$(cat f); {form}; t=test; $t -n "$x""#);
        assert_eq!(scope(&cmd), None, "cmd: {cmd}");
    }
}

#[test]
fn every_untracked_ifs_form_holds_an_unquoted_operand() {
    for form in UNTRACKED_IFS_FORMS {
        let cmd = format!("{form}; v=as; ls $v");
        assert_eq!(scope(&cmd), None, "cmd: {cmd}");
    }
}

/// A prefix assignment on the very command whose operand is expanded, and
/// an `IFS` bound around or inside a `$(…)` body.
#[test]
fn prefix_and_substitution_ifs_bindings_are_held() {
    for cmd in [
        "v=as; IFS=s ls $v",
        r#"x=$(cat f); t=test; IFS=s $t -n "$x""#,
        r#"IFS=s; y=$(v=as; ls $v); echo "$y""#,
        r#"y=$(IFS=s; v=as; ls $v); echo "$y""#,
    ] {
        assert_eq!(scope(cmd), None, "cmd: {cmd}");
    }
}

/// Fail-closed is not "any `IFS` token": a line that only mentions `IFS` as
/// data binds nothing and stays a read.
#[test]
fn ifs_as_plain_data_is_still_a_read() {
    for cmd in ["grep IFS f; v=as; ls $v", "grep 'IFS' f; v=as; ls $v"] {
        assert_eq!(scope(cmd).as_deref(), Some("local:ro"), "cmd: {cmd}");
    }
}

/// The list above is not vacuous: in real bash each portable form does
/// rebind `IFS` to `s`. The check reads `IFS` itself rather than how `$v`
/// splits, because bash 3.2 (macOS) can keep splitting on a stale field
/// separator after `${IFS:=…}` while bash 4+ splits on the new one; the
/// classifier must refuse the binding either way. Forms that need bash 4+
/// (`mapfile`, `declare -n`) or a function (`local`) are left out so the
/// check runs on the bash 3.2 macOS ships.
#[test]
#[cfg_attr(
    mur_no_bash,
    ignore = "no usable bash on PATH; see hitl/dest/bash_gate.rs"
)]
fn the_portable_forms_really_rebind_ifs_in_bash() {
    use std::process::Command;
    if !bash_or_skip("the IFS-binding differential") {
        return;
    }
    for form in [
        "declare IFS=s",
        "typeset IFS=s",
        "read IFS <<< s",
        "printf -v IFS s",
        "eval IFS=s",
        r#"IFS=; : "${IFS:=s}""#,
        r#"unset IFS; : "${IFS=s}""#,
        r#"IFS=; echo "${IFS:=s}" >/dev/null"#,
        r#"declare I\FS=s"#,
        r#"declare "I"FS=s"#,
        r#"declare I''FS=s"#,
        r#"declare "IFS=s""#,
        r#"printf -v I\FS s"#,
        r#"read -r I\FS <<< s"#,
        r#"eval 'I''FS=s'"#,
        r#"n=I; printf -v "${n}FS" s"#,
        r#"n=IFS; read "$n" <<< s"#,
        r#"n=IFS; declare "$n=s""#,
        r#"n=IFS; eval "$n=s""#,
    ] {
        let script = format!(r#"{form}; printf '<%s>' "$IFS""#);
        let out = Command::new("bash")
            .args(["-c", &script])
            .output()
            .expect("run bash");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "<s>",
            "form did not rebind IFS: {form}"
        );
    }
}

/// Pairs that differ only in an assignment: the left side reads, the right
/// side can assign. No opaque name appears, so the only thing that can tell
/// the two apart is the expansion-assignment check itself (review of #2923).
/// The words are quoted because an unquoted `${…}` and any `$((…))` are
/// refused by other checks already, which would make a pair prove nothing.
/// Arithmetic reads go through `n=1`: a name bound to plain digits is the
/// only thing an arithmetic context may read (see `VALUE_FORMS`).
const OPERATOR_PAIRS: &[(&str, &str)] = &[
    (r#"echo "${IFS-s}""#, r#"echo "${IFS=s}""#),
    (r#"echo "${IFS:-s}""#, r#"echo "${IFS:=s}""#),
    (r#"n=1; echo "${a[n]}""#, r#"n=1; echo "${a[IFS=n]}""#),
    (r#"n=1; echo "${#a[n]}""#, r#"n=1; echo "${#a[IFS=n]}""#),
    (r#"n=1; echo "${y:n}""#, r#"n=1; echo "${y:IFS=n}""#),
    (r#"n=1; echo "$[n]""#, r#"n=1; echo "$[IFS=n]""#),
    (r#"n=1; echo "$[n]""#, r#"n=1; echo "$[n++]""#),
    (r#"echo "${y:-${IFS-s}}""#, r#"echo "${y:-${IFS:=s}}""#),
    (
        r#"n=1; echo "${y:-${a[n]}}""#,
        r#"n=1; echo "${y:-${a[IFS=n]}}""#,
    ),
];

fn pair_lines(form: &str) -> [String; 2] {
    [
        format!("{form}; t=test; $t -n s"),
        format!("{form}; v=as; ls $v"),
    ]
}

#[test]
fn the_read_side_of_each_pair_is_a_read() {
    let bad: Vec<String> = OPERATOR_PAIRS
        .iter()
        .flat_map(|(read, _)| pair_lines(read))
        .filter(|cmd| scope(cmd).as_deref() != Some("local:ro"))
        .collect();
    assert!(bad.is_empty(), "refused reads: {bad:#?}");
}

#[test]
fn the_assigning_side_of_each_pair_is_held() {
    let passed: Vec<String> = OPERATOR_PAIRS
        .iter()
        .flat_map(|(_, assign)| pair_lines(assign))
        .filter(|cmd| scope(cmd).is_some())
        .collect();
    assert!(passed.is_empty(), "assignments let through: {passed:#?}");
}

/// A `$(…)` body is tracked as its own segments, so a long option inside one
/// is not mistaken for arithmetic `--`.
#[test]
fn command_substitution_options_are_not_arithmetic() {
    let cmd = r#"y=$(ls --color=never f); echo "$y""#;
    assert_eq!(scope(cmd).as_deref(), Some("local:ro"), "cmd: {cmd}");
}

/// Bash evaluates a variable's value as arithmetic in turn, so a context
/// with no operator in its source can still assign: the operator is in the
/// value (review of #2923). Each line is held whatever position the guard
/// sits in.
const VALUE_FORMS: &[&str] = &[
    r#"n=IFS=1; echo "${a[n]}""#,
    r#"n=IFS=1; echo "${#a[n]}""#,
    r#"n=IFS=1; echo "${y:n}""#,
    r#"n=IFS=1; echo "${y:0:n}""#,
    r#"n=IFS=1; echo "$[n]""#,
    r#"n=IFS=1; echo "$((n))""#,
    r#"n=IFS++; echo "${a[n]}""#,
    r#"n=m; m=IFS=1; echo "${a[n]}""#,
    r#"for n in 1 IFS=1; do echo "${a[n]}"; done"#,
    r#"n=IFS=1; echo "${@:n}""#,
    r#"echo "${a[n]}""#,
    // Third review of #2923: a special parameter's offset, an indirection,
    // a name glued from expansions, and a binding that runs too late.
    r#"n=IFS=1; echo "${#:n}""#,
    r#"n=IFS=1; echo "${#:0:n}""#,
    r#"n=IFS=1; echo "${1:n}""#,
    r#"n=IFS=1; echo "${-:n}""#,
    r#"ref=a[n]; n=IFS=1; echo "${!ref}""#,
    r#"n=1; n1=IFS=1; echo "${a[n$n]}""#,
    r#"n=1; n1=IFS=1; echo "${a[n${n}]}""#,
    r#"n=1; n1=IFS=1; echo "$((n$n))""#,
    r#"n=1; echo "${a[n]}"; n=IFS=1"#,
    r#"echo "${a[n]}"; n=1"#,
    r#"true && n=1; echo "${a[n]}""#,
    r#"false || n=1; echo "${a[n]}""#,
    r#"n=1 | true; echo "${a[n]}""#,
    r#"if true; then n=1; fi; echo "${a[n]}""#,
    r#"for i in 1; do n=1; done; echo "${a[n]}""#,
    // Not the block's first statement, so no keyword marks it: only the
    // block depth says it may never run.
    r#"if false; then echo x; n=1; fi; echo "${a[n]}""#,
    r#"while false; do echo x; n=1; done; echo "${a[n]}""#,
    r#"for i in 1; do echo x; n=1; done; echo "${a[n]}""#,
    // Fourth review: an empty loop list binds nothing, so the inherited `n`
    // is read; the trailing `n=1` keeps `vars[n]` non-empty, which would
    // otherwise hide the bug.
    r#"for n in; do echo x; done; echo "${a[n]}"; n=1"#,
    // Bash rewrites `_` after every command.
    r#"_=1; echo IFS=1; echo "${a[_]}""#,
    r#"_=1; echo "${a[_]}""#,
    // A binding on the right of a pipe runs in a subshell; one after a
    // binary separator and a newline may never run.
    r#"true | n=1; echo "${a[n]}""#,
    "true &&\nn=1; echo \"${a[n]}\"",
    // Glued on the right: `${n}0` reads the name `a0` when `n=a`.
    r#"n=a; a0=IFS=1; echo "${a[${n}0]}""#,
    // Fifth review: the `n=1` inside the skipped group is not certain.
    // `expand` counts `{ …; }` as depth (#2974, pinned at that seam by
    // `shell_flow::depth_tests`); a segment opening with `{` is also never
    // a read, so this holds on both counts.
    r#"true || { echo x; n=1; }; echo "${a[n]}""#,
];

#[test]
fn a_value_read_by_arithmetic_is_held() {
    let passed: Vec<String> = VALUE_FORMS
        .iter()
        .flat_map(|f| pair_lines(f))
        .filter(|cmd| scope(cmd).is_some())
        .collect();
    assert!(passed.is_empty(), "value forms let through: {passed:#?}");
}

/// Controls: arithmetic over names bound only to plain digits, or with no
/// name at all, stays a read.
#[test]
fn arithmetic_over_digit_values_is_a_read() {
    let bad: Vec<String> = [
        r#"n=2; echo "${a[n]}""#,
        r#"n=2; echo "${y:0:n}""#,
        r#"echo "${a[1]}""#,
        r#"echo "${a[@]}""#,
        r#"echo "${y:-x}""#,
        r#"n=1; m=2; echo "${a[n+m]}""#,
        r#"n=1; echo "${a[$n]}""#,
        r#"n=1; echo "${a[${n}+1]}""#,
        r#"n=1; echo "${#a[n]}""#,
        r#"echo "${#:1}""#,
        r#"n=1; for i in 1 2; do echo "${a[n]}"; done"#,
    ]
    .iter()
    .flat_map(|f| pair_lines(f))
    .filter(|cmd| scope(cmd).as_deref() != Some("local:ro"))
    .collect();
    assert!(bad.is_empty(), "refused reads: {bad:#?}");
}

/// The scanner itself skips a `$(…)` body and still sees `$((…))`; the
/// classifier-level test above cannot show this, because the binding takes
/// the `y=$(…)` word before the scanner sees it.
#[test]
fn the_scanner_skips_command_substitution_bodies() {
    let none = |_: &str| false;
    assert!(!shell_flow::expansion_may_assign(
        "$(ls --color=never f)",
        &none
    ));
    assert!(!shell_flow::expansion_may_assign(
        "$( (ls --color=never) )",
        &none
    ));
    assert!(shell_flow::expansion_may_assign("$((x--))", &none));
    assert!(shell_flow::expansion_may_assign("$(( x ))", &none));
}

/// Known over-report, pinned: the operator check is shape-blind, so a read
/// whose pattern or default merely contains `--` or `=` is held too.
/// Narrowing it needs a parser for each `${…}` operator; refusing is safe.
#[test]
fn known_limitation_operator_text_in_a_pattern_is_held() {
    for cmd in [r#"echo "${x#--}""#, r#"echo "${url:-http://h?a=b}""#] {
        assert_eq!(scope(cmd), None, "cmd: {cmd}");
    }
}

/// `VALUE_FORMS` is not vacuous: real bash assigns `IFS` through the value.
#[test]
#[cfg_attr(
    mur_no_bash,
    ignore = "no usable bash on PATH; see hitl/dest/bash_gate.rs"
)]
fn a_value_really_assigns_through_arithmetic_in_bash() {
    use std::process::Command;
    if !bash_or_skip("the arithmetic-value differential") {
        return;
    }
    // `${#a[n]}` and the unbound `${a[n]}` are left out: bash 3.2 does not
    // evaluate a subscript to count an unset array, and an unbound name
    // assigns nothing. The classifier holds them all the same.
    // The forms past the first review are classifier shapes (order, glue,
    // quoting); the ones bash really runs as assignments are pinned in
    // `the_third_review_forms_really_assign_in_bash`.
    let skip = [r#"n=IFS=1; echo "${#a[n]}""#, r#"echo "${a[n]}""#];
    let first_review = VALUE_FORMS
        .iter()
        .position(|f| f.starts_with(r#"n=IFS=1; echo "${#:n}""#))
        .unwrap_or(VALUE_FORMS.len());
    for form in VALUE_FORMS[..first_review]
        .iter()
        .filter(|f| !skip.contains(f))
    {
        let script = format!(r#"y=abc; set -- a b; {form} >/dev/null; printf '<%s>' "$IFS""#);
        let out = Command::new("bash")
            .args(["-c", &script])
            .output()
            .expect("run bash");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "<1>",
            "form did not assign IFS: {form}"
        );
    }
}

/// The third review's forms are not vacuous either: each really assigns
/// `IFS` in bash. `n` starts as the inherited value the classifier cannot
/// see.
#[test]
#[cfg_attr(
    mur_no_bash,
    ignore = "no usable bash on PATH; see hitl/dest/bash_gate.rs"
)]
fn the_third_review_forms_really_assign_in_bash() {
    use std::process::Command;
    if !bash_or_skip("the third-review differential") {
        return;
    }
    for form in [
        r#"set -- a b c; n=IFS=1; echo "${#:n}""#,
        r#"ref=a[n]; n=IFS=1; echo "${!ref}""#,
        r#"n=1; n1=IFS=1; echo "${a[n$n]}""#,
        r#"echo "${a[n]}"; n=1"#,
        r#"if false; then echo x; n=1; fi; echo "${a[n]}""#,
        r#"for n in; do echo x; done; echo "${a[n]}"; n=1"#,
        r#"_=1; echo IFS=1; echo "${a[_]}""#,
        r#"n=a; a0=IFS=1; echo "${a[${n}0]}""#,
    ] {
        let script = format!(r#"n=IFS=1; {{ {form}; }} >/dev/null; printf '<%s>' "$IFS""#);
        let out = Command::new("bash")
            .args(["-c", &script])
            .output()
            .expect("run bash");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "<1>",
            "form did not assign IFS: {form}"
        );
    }
}

/// An array index under `test -v` is arithmetic and can run a command,
/// whatever the line binds; plain `test` operands stay reads.
#[test]
fn a_test_operand_with_an_array_index_is_held() {
    for cmd in [
        "test -v 'a[$(touch pwned)]'",
        "[ -v 'a[$(touch pwned)]' ]",
        "t=test; $t -v 'a[$(touch pwned)]'",
        "k='a[$(touch pwned)]'; test -v \"$k\"",
    ] {
        assert_eq!(scope(cmd), None, "cmd: {cmd}");
    }
    for cmd in ["test -v a", "test -f README.md", "[ -n s ]"] {
        assert_eq!(scope(cmd).as_deref(), Some("local:ro"), "cmd: {cmd}");
    }
}

/// Review finding M3 on #2975: a binding inside a real `case` arm may never
/// run, so the full classifier must not prove the read after it.
#[test]
fn a_binding_inside_a_case_arm_is_not_proved_by_the_classifier() {
    for cmd in [
        r#"case x in y) n=1;; esac; echo "${a[n]}""#,
        r#"case x in (y) n=1;; esac; echo "${a[n]}""#,
    ] {
        assert_eq!(scope(cmd), None, "cmd: {cmd}");
    }
}
