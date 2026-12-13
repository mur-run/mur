//! A consent gate must ask `mur_common::presence`, never `stdin().is_terminal()`.
//!
//! A sandboxed agent that can allocate a PTY (`script`, `tmux`) gets a tty on
//! stdin and can type its own "yes". `presence::human_terminal` /
//! `human_stdin` add the kernel's "not sandboxed" check; a bare tty check
//! does not. This test fails on any `stdin` tty check in `mur-core/src` that
//! is not in [`ALLOWED`], so a new gate cannot quietly regress.
//!
//! To add a site: if it decides whether to ask a person before doing
//! something, use `presence` instead. Only list it here when a non-tty stdin
//! makes the code do *less* (skip a prompt and proceed with the same safe
//! outcome, or change display), and say why.

use std::path::{Path, PathBuf};

/// `(file relative to mur-core/src, why a bare tty check is fine there)`.
const ALLOWED: &[(&str, &str)] = &[
    (
        "cmd/browser/setup.rs",
        "doc comment naming the caller's argument, not a check",
    ),
    (
        "cmd/deep_research/secret.rs",
        "chooses hidden vs. piped key input; approves nothing",
    ),
    (
        "cmd/skill_consolidate.rs",
        "extra prompt only on a tty; `--apply` already is the consent",
    ),
    (
        "cmd/skill_doctor.rs",
        "extra prompt only on a tty; `--apply` already is the consent",
    ),
    (
        "cmd/official.rs",
        "picks interactive menus; the install itself needs no tty",
    ),
];

/// Spellings that read stdin's tty state.
const PATTERNS: &[&str] = &["stdin().is_terminal()", "stdin.is_terminal()"];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read src dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn consent_gates_use_presence_not_a_bare_tty_check() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);

    let mut offenders = Vec::new();
    for file in &files {
        let rel = file
            .strip_prefix(&src)
            .expect("under src")
            .to_string_lossy()
            .replace('\\', "/");
        if ALLOWED.iter().any(|(f, _)| *f == rel) {
            continue;
        }
        let text = std::fs::read_to_string(file).expect("read source");
        for (i, line) in text.lines().enumerate() {
            if PATTERNS.iter().any(|p| line.contains(p)) {
                offenders.push(format!("{rel}:{}: {}", i + 1, line.trim()));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "stdin tty check outside the allowlist; a consent gate must use \
         mur_common::presence::human_terminal() / human_stdin():\n{}",
        offenders.join("\n")
    );
}

/// An allowlist entry for a file that no longer has the pattern is stale and
/// would silently exempt a future gate added to that file.
#[test]
fn allowlist_has_no_stale_entries() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for (rel, _) in ALLOWED {
        let text = std::fs::read_to_string(src.join(rel))
            .unwrap_or_else(|e| panic!("allowlisted {rel} unreadable: {e}"));
        assert!(
            PATTERNS.iter().any(|p| text.contains(p)),
            "{rel} is allowlisted but has no stdin tty check; drop it"
        );
    }
}
