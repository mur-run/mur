//! Differential tests for the `printf` read rule: the allowlist is only as
//! good as its agreement with the real shell, so each accepted format in the
//! `PRINTF_SAFE` fixture is run in `bash` and must exit 0 and leave every
//! shell variable and the cwd alone.
//!
//! The file check is narrow on purpose: it only sees an entry still present
//! in the fresh, empty directory the command ran in. A write elsewhere, a
//! change to a file that already existed, or a file created and removed again
//! all pass it. It is a tripwire for the obvious case, not proof that an
//! accepted command has no file side effect.

use super::bash_gate::bash_or_skip;
use super::*;
use std::process::Command;

fn scope(cmd: &str) -> Option<String> {
    classify_bash(cmd).map(|s| s.key())
}

/// Accepted `printf` lines covering flags, `*` widths, escapes, argument
/// reuse and adjacent `%`: none may assign a variable or create a file.
const PRINTF_SAFE: &[&str] = &[
    "printf '%-5s|%05d|%+.2f|%#x|% d' a 1 2 3 4",
    "printf '%*s|%-*.*s|%.*d' 3 a 4 2 bc 3 7",
    "printf '%lq %hd %Lf %jd %zd %td' a 1 2 3 4 5",
    "printf 'a\\045n\\n' x y",
    "printf '%b' 'a\\045n' x",
    "printf '%s %s\\n' a b c d e x y",
    "printf '%%%s%%%%n' x y",
    "printf '%q%%n' a x",
    "printf '%c%i%o%u%X%e%E%g%G%a%A%F' a 1 2 3 4 5 6 7 8 9 10 11",
];

/// Lines bash really does assign through; they must be refused, and at
/// least one must be observed to fire so the harness is not vacuous.
const PRINTF_WRITES: &[&str] = &[
    "printf '%n' x",
    "printf '%q%n' a x",
    "printf '%lq%n' a x",
    "printf '%5n' y",
];

/// Shell variables that change on their own between two snapshots, plus the
/// harness's own locals. Everything else must be byte-identical. bash 3.2
/// prints some entries without a `declare` prefix, so both forms are matched.
const VOLATILE: &str = "_|BASH_[A-Z_]+|BASHPID|PIPESTATUS|RANDOM|SRANDOM|SECONDS|LINENO|EPOCH[A-Z]*|FUNCNAME|MUR_[A-Z0-9]+";

/// What running one line did, observed from inside the same bash process.
struct Effect {
    /// Any non-volatile shell variable changed (not just `x`/`y`).
    vars_changed: bool,
    /// `pwd -P` differs after the line.
    moved: bool,
    /// The fresh working directory is no longer empty.
    wrote: bool,
    /// Exit status of the line itself.
    status: i32,
}

impl Effect {
    fn any(&self) -> bool {
        self.vars_changed || self.moved || self.wrote
    }
}

/// Run `cmd` in a fresh directory with `x` and `y` preset, snapshotting every
/// shell variable and the physical cwd before and after.
fn side_effect(dir: &std::path::Path, cmd: &str) -> Effect {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    let snap = format!("declare -p | grep -vE '^(declare -[^ ]* )?({VOLATILE})='");
    let script = format!(
        "x=keep; y=keep\nMUR_B=$({snap}); MUR_D=$(pwd -P)\n{cmd}\nMUR_RC=$?\n\
         MUR_A=$({snap}); echo\n\
         echo \"@@rc=$MUR_RC\"\n\
         [ \"$MUR_B\" = \"$MUR_A\" ] && echo @@vars=same || echo @@vars=changed\n\
         [ \"$MUR_D\" = \"$(pwd -P)\" ] && echo @@pwd=same || echo @@pwd=moved\n"
    );
    let run = Command::new("bash")
        .args(["-c", &script])
        .current_dir(dir)
        .output()
        .expect("bash runs");
    let out = String::from_utf8_lossy(&run.stdout);
    let tag = |k: &str| {
        out.lines()
            .rev()
            .find_map(|l| l.strip_prefix(k))
            .unwrap_or_else(|| panic!("harness lost {k} for {cmd}: {out}"))
            .to_string()
    };
    Effect {
        vars_changed: tag("@@vars=") != "same",
        moved: tag("@@pwd=") != "same",
        // Only what is left in this directory; see the module note.
        wrote: std::fs::read_dir(dir).unwrap().next().is_some(),
        status: tag("@@rc=").parse().expect("numeric status"),
    }
}

#[test]
#[cfg_attr(
    mur_no_bash,
    ignore = "no usable bash on PATH; see hitl/dest/bash_gate.rs"
)]
fn accepted_printf_formats_have_no_side_effect_in_real_bash() {
    if !bash_or_skip("the printf differential") {
        return;
    }
    let dir = std::env::temp_dir().join(format!("mur-printf-{}", std::process::id()));
    for cmd in PRINTF_SAFE {
        assert_eq!(scope(cmd).as_deref(), Some("local:ro"), "must prove: {cmd}");
        let e = side_effect(&dir, cmd);
        assert!(
            !e.vars_changed && !e.moved && !e.wrote,
            "an accepted printf had a side effect: {cmd} (vars={}, pwd={}, files={})",
            e.vars_changed,
            e.moved,
            e.wrote
        );
        assert_eq!(e.status, 0, "an accepted printf failed in bash: {cmd}");
    }
    let mut fired = Vec::new();
    for cmd in PRINTF_WRITES {
        assert_ne!(scope(cmd).as_deref(), Some("local:ro"), "must ask: {cmd}");
        if side_effect(&dir, cmd).any() {
            fired.push(*cmd);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        fired.contains(&PRINTF_WRITES[0]),
        "`%n` did not assign; fired: {fired:?}"
    );
    assert!(
        fired.contains(&PRINTF_WRITES[1]),
        "`%q%n` did not assign; fired: {fired:?}"
    );
}

/// Review round 4: the shell rewrites words before `printf` sees them. A
/// bare glob can become `%n` or `-v` from a file name, and `${x:=v}` assigns
/// while expanding, whatever the format. None of these may be a read.
#[test]
fn printf_words_the_shell_rewrites_are_not_reads() {
    for cmd in [
        "printf * x",
        "printf %* x",
        "printf ? x",
        "printf [%]n x",
        "printf {%n,} x",
        "printf '%s' \"${x:=changed}\"",
        "printf '%s' \"${x=changed}\"",
        "printf '%s' ${x:=changed}",
        "printf '%s' \"${x:-a}\"",
    ] {
        assert_eq!(scope(cmd), None, "{cmd} must ask");
    }
}

/// The glob attack is real: in a directory holding a file named `%n`,
/// `printf * x` assigns `x`.
#[test]
#[cfg_attr(
    mur_no_bash,
    ignore = "no usable bash on PATH; see hitl/dest/bash_gate.rs"
)]
fn bare_glob_format_assigns_in_real_bash() {
    if !bash_or_skip("`bare_glob_format_assigns_in_real_bash`") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("%n"), b"").unwrap();
    let out = Command::new("bash")
        .current_dir(dir.path())
        .args(["-c", "x=; printf * x >/dev/null; printf %s \"$x\""])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "0");
}

/// Review round 5: tilde expansion and a `for` loop over a glob both hand
/// `printf` a format the classifier never sees as text.
const PRINTF_ROUND5: &[&str] = &[
    "printf ~ x",
    "printf ~/ x",
    "printf ~root x",
    "for v in a*; do printf \"$v\" y; done",
    "for v in ~; do printf \"$v\" y; done",
    "for v in {a,%n}; do printf \"$v\" y; done",
];

#[test]
fn printf_format_from_tilde_or_loop_glob_is_not_a_read() {
    for cmd in PRINTF_ROUND5 {
        assert_eq!(scope(cmd), None, "{cmd} must ask");
    }
}

/// Both round-5 attacks really assign in bash, and `${x:=v}` assigns when
/// `x` starts unset (the earlier fixture pre-set it, so `:=` never fired).
#[test]
#[cfg_attr(
    mur_no_bash,
    ignore = "no usable bash on PATH; see hitl/dest/bash_gate.rs"
)]
fn tilde_loop_and_unset_default_assign_in_real_bash() {
    if !bash_or_skip("`tilde_loop_and_unset_default_assign_in_real_bash`") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a%n"), b"").unwrap();
    let run = |script: &str| {
        let out = Command::new("bash")
            .current_dir(dir.path())
            .env("HOME", "%n")
            .args(["-c", script])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert_eq!(run("x=; printf ~ x >/dev/null; printf %s \"$x\""), "0");
    assert_eq!(
        run("y=; for v in a*; do printf \"$v\" y; done >/dev/null; printf %s \"$y\""),
        "1"
    );
    assert_eq!(
        run("unset x; printf '%s' \"${x:=changed}\" >/dev/null; printf %s \"$x\""),
        "changed"
    );
}

/// Review round 6: bash also tilde-expands after `=` or `:` in an
/// assignment-shaped word, so the text written in a binding (or a format
/// like `a=~`) is not the value `printf` receives. `export` additionally
/// brace-expands its argument on bash 3.2.
const PRINTF_ROUND6: &[&str] = &[
    "x=a:~; printf \"$x\" y",
    "x=~; printf \"$x\" y",
    "x=~+; printf \"$x\" y",
    "x=~-; printf \"$x\" y",
    "x=a:~+:b; printf \"$x\" y",
    "x=\"a\":~; printf \"$x\" y",
    "export x=a:~; printf \"$x\" y",
    "printf a=~ y",
    "printf a=b:~ y",
    "for v in a=~; do printf \"$v\" y; done",
    "export x=%{d,n}; printf \"$x\" y",
    "x=a\"b\":~; printf \"$x\" y",
    "printf a~ y",
];

/// Quoting the tilde keeps the written text, so these stay reads. (A quoted
/// binding such as `x="a:~"` already asks for an unrelated reason: `binding`
/// refuses any quoted assignment word.)
const PRINTF_QUOTED_TILDE: &[&str] = &["printf '~' y", "printf \"a=~\" y"];

#[test]
fn printf_format_with_a_quoted_tilde_is_still_a_read() {
    for cmd in PRINTF_QUOTED_TILDE {
        assert!(scope(cmd).is_some(), "{cmd} must not ask");
    }
}

#[test]
fn printf_format_from_a_tilde_in_a_binding_is_not_a_read() {
    let passed: Vec<_> = PRINTF_ROUND6
        .iter()
        .filter(|cmd| scope(cmd).is_some())
        .collect();
    assert!(passed.is_empty(), "these must ask: {passed:#?}");
}

/// The round-6 attack really assigns in bash, and quoting the tilde really
/// disarms it. Only forms every bash version agrees on are asserted here.
#[test]
#[cfg_attr(
    mur_no_bash,
    ignore = "no usable bash on PATH; see hitl/dest/bash_gate.rs"
)]
fn tilde_in_an_assignment_assigns_in_real_bash() {
    if !bash_or_skip("`tilde_in_an_assignment_assigns_in_real_bash`") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let run = |script: &str| {
        let out = Command::new("bash")
            .current_dir(dir.path())
            .env("HOME", "%n")
            .args(["-c", &format!("y=; {script} >/dev/null; printf %s \"$y\"")])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert_eq!(run("x=a:~; printf \"$x\" y"), "2");
    assert_eq!(run("x=~; printf \"$x\" y"), "0");
    assert_eq!(run("x=\"a\":~; printf \"$x\" y"), "2");
    assert_eq!(run("export x=a:~; printf \"$x\" y"), "2");
    assert_eq!(run("x=\"a:~\"; printf \"$x\" y"), "");
    assert_eq!(run("x='~'; printf \"$x\" y"), "");
    assert_eq!(run("printf a=~ y"), "2");
    assert_eq!(run("for v in a=~; do printf \"$v\" y; done"), "2");
    assert_eq!(run("printf '~' y"), "");
    assert_eq!(run("printf \"a=~\" y"), "");
}
