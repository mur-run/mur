//! Spec 2026-12-06 D3: a consent gate must not trust a tty.
//!
//! An agent that can open a pseudo-terminal gets a real tty on stdin with
//! nobody behind it. Gates therefore ask `mur_common::presence`, which also
//! asks the kernel whether this process is inside a MUR agent sandbox.
//!
//! This test fails on any new `stdin…is_terminal()` in the CLI source that is
//! not in the allowlist below. Adding a file to the allowlist is a claim that
//! it never decides whether a person may approve something — say why.

use std::path::Path;

/// Files allowed to test stdin for a tty directly, with the reason.
const DISPLAY_OR_INPUT_ONLY: &[(&str, &str)] = &[(
    "src/cmd/deep_research/secret.rs",
    "chooses hidden-prompt vs piped read for an API key; approves nothing",
)];

/// Source trees that hold CLI gates.
const SCANNED: &[&str] = &["src/cmd", "src/dispatch"];

fn stdin_tty_check(line: &str) -> bool {
    let code = line.split("//").next().unwrap_or("");
    code.contains("is_terminal()") && code.contains("stdin")
}

#[test]
fn no_consent_gate_trusts_a_bare_stdin_tty() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut offenders = Vec::new();
    for tree in SCANNED {
        for entry in walkdir::WalkDir::new(root.join(tree)) {
            let entry = entry.expect("walk source tree");
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if DISPLAY_OR_INPUT_ONLY.iter().any(|(f, _)| *f == rel) {
                continue;
            }
            let text = std::fs::read_to_string(path).expect("read source file");
            for (i, line) in text.lines().enumerate() {
                if stdin_tty_check(line) {
                    offenders.push(format!("{rel}:{}: {}", i + 1, line.trim()));
                }
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "consent gates must use mur_common::presence, not a bare stdin tty check \
         (spec 2026-12-06 D3). If a site is display-only, add it to \
         DISPLAY_OR_INPUT_ONLY with a reason:\n  {}",
        offenders.join("\n  ")
    );
}

#[test]
fn allowlist_entries_still_exist() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for (f, why) in DISPLAY_OR_INPUT_ONLY {
        assert!(root.join(f).is_file(), "stale allowlist entry {f} ({why})");
    }
}
