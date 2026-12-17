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
];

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
