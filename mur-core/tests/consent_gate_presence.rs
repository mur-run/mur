//! Spec 2026-12-06 D3: a consent gate must not trust a tty.
//!
//! An agent that can open a pseudo-terminal gets a real tty on stdin with
//! nobody behind it. Gates therefore ask `mur_common::presence`, which also
//! asks the kernel whether this process is inside a MUR agent sandbox.
//!
//! What this lint catches, per file in the scanned trees: any tty probe
//! (`is_terminal(`, `IsTerminal::is_terminal`, `isatty(`, `atty::`) in a file
//! that also touches stdin (`stdin`, `STDIN_FILENO`, fd `0` to `isatty`).
//! Matching on the file, not the line, covers probes split across lines or
//! made through a renamed handle.
//!
//! What it cannot catch: a probe reached through a helper defined outside the
//! scanned trees, or a stdin handle that arrives as a parameter in a file
//! that never names stdin. It is a tripwire for the common shapes, not a
//! proof; the behavioral probe in `mur-agent-runtime` (`presence_probe`)
//! checks the helpers themselves.
//!
//! Exemptions are per probe line, not per file: each names the file, the
//! exact trimmed line, how many times that line occurs, and why that probe
//! approves nothing. A new probe in an exempt file still fails, and so does
//! one more copy of an exempt line: the count covers only the copies
//! reviewed.

use std::collections::HashMap;
use std::path::Path;

/// `(file, exact trimmed line, occurrences, reason)` for probes that decide
/// no consent.
const DISPLAY_OR_INPUT_ONLY: &[(&str, &str, usize, &str)] = &[
    (
        "src/cmd/deep_research/secret.rs",
        "if std::io::stdin().is_terminal() {",
        1,
        "chooses hidden-prompt vs piped read for an API key; approves nothing",
    ),
    (
        "src/cmd/deep_research/secret.rs",
        "if !std::io::stdin().is_terminal() {",
        1,
        "test guard: only runs the piped-read case when stdin is a pipe",
    ),
    (
        "src/cmd/agent/install.rs",
        "if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {",
        1,
        "picks interactive model setup vs a printed hint; approves nothing",
    ),
];

/// Source trees that hold CLI gates.
const SCANNED: &[&str] = &["src/cmd", "src/dispatch"];

/// Probe shapes. `is_terminal(` also matches `IsTerminal::is_terminal(`.
const PROBES: &[&str] = &["is_terminal(", "isatty(", "atty::"];

/// Ways a file reaches stdin.
const STDIN_MARKERS: &[&str] = &["stdin", "STDIN_FILENO", "isatty(0)"];

fn code_part(line: &str) -> &str {
    line.split("//").next().unwrap_or("")
}

/// Lines holding a tty probe. `is_terminal()` on a job/run state enum
/// (`state.is_terminal()`, `status.is_terminal()`) means "finished", not
/// "tty", and has no `IsTerminal` import to pair with; it is skipped by
/// requiring the file to import or name the trait for `is_terminal`.
fn probe_lines(text: &str) -> Vec<(usize, String)> {
    let uses_trait = text.contains("IsTerminal");
    text.lines()
        .enumerate()
        .filter(|(_, l)| {
            let c = code_part(l);
            PROBES
                .iter()
                .any(|p| c.contains(p) && (*p != "is_terminal(" || uses_trait))
        })
        .map(|(i, l)| (i + 1, l.trim().to_string()))
        .collect()
}

fn touches_stdin(text: &str) -> bool {
    text.lines()
        .map(code_part)
        .any(|c| STDIN_MARKERS.iter().any(|m| c.contains(m)))
}

/// How many copies of `line` in `rel` are exempt (0 when none).
fn exempt_count(rel: &str, line: &str) -> usize {
    DISPLAY_OR_INPUT_ONLY
        .iter()
        .find(|(f, l, _, _)| *f == rel && *l == line)
        .map_or(0, |(_, _, n, _)| *n)
}

/// Probe lines not covered by an exemption. Copies of an exempt line beyond
/// its allowed count are offenders, so a duplicated line cannot ride on
/// another copy's review.
fn offenders_in(rel: &str, text: &str) -> Vec<String> {
    if !touches_stdin(text) {
        return Vec::new();
    }
    let mut seen: HashMap<String, usize> = HashMap::new();
    probe_lines(text)
        .into_iter()
        .filter(|(_, l)| {
            let n = seen.entry(l.clone()).or_insert(0);
            *n += 1;
            *n > exempt_count(rel, l)
        })
        .map(|(n, l)| format!("{rel}:{n}: {l}"))
        .collect()
}

fn scanned_files() -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut out = Vec::new();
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
            let text = std::fs::read_to_string(path).expect("read source file");
            out.push((rel, text));
        }
    }
    out
}

#[test]
fn no_consent_gate_trusts_a_bare_stdin_tty() {
    let offenders: Vec<String> = scanned_files()
        .iter()
        .flat_map(|(rel, text)| offenders_in(rel, text))
        .collect();
    assert!(
        offenders.is_empty(),
        "consent gates must use mur_common::presence, not a bare stdin tty check \
         (spec 2026-12-06 D3). If a probe is display-only, add its exact line \
         to DISPLAY_OR_INPUT_ONLY with a reason:\n  {}",
        offenders.join("\n  ")
    );
}

#[test]
fn allowlist_entries_still_exist() {
    let files = scanned_files();
    for (f, line, count, why) in DISPLAY_OR_INPUT_ONLY {
        let text = files
            .iter()
            .find(|(rel, _)| rel == f)
            .map(|(_, t)| t)
            .unwrap_or_else(|| panic!("stale allowlist entry {f} ({why})"));
        let found = text.lines().filter(|l| l.trim() == *line).count();
        assert_eq!(
            found, *count,
            "allowlist count for {f}: {line:?} is {count}, source has {found} ({why})"
        );
    }
}

/// The shapes the old one-line rule missed are caught now.
#[test]
fn lint_catches_split_renamed_and_libc_probes() {
    let cases = [
        // Split across lines.
        "use std::io::IsTerminal;\nfn f() { let ok = std::io::stdin()\n    .is_terminal(); }",
        // Renamed handle.
        "use std::io::IsTerminal;\nfn f() { let input = std::io::stdin(); input.is_terminal(); }",
        // Fully qualified trait call.
        "fn f() { std::io::IsTerminal::is_terminal(&std::io::stdin()); }",
        // libc.
        "fn f() { unsafe { libc::isatty(libc::STDIN_FILENO) }; }",
        "fn f() { unsafe { libc::isatty(0) }; }",
    ];
    for src in cases {
        assert!(
            !offenders_in("src/cmd/x.rs", src).is_empty(),
            "missed: {src}"
        );
    }
    // Not a tty probe: a job-state enum's `is_terminal()`.
    let state = "fn f(s: State) -> bool { s.is_terminal() }\nfn g() { std::io::stdin(); }";
    assert!(offenders_in("src/cmd/x.rs", state).is_empty());
    // An exempt file gets no blanket pass: a new probe there still fails.
    let extra = "use std::io::IsTerminal;\nfn f() { let s = std::io::stdin(); s.is_terminal(); }";
    assert!(!offenders_in("src/cmd/deep_research/secret.rs", extra).is_empty());
}

/// An exemption covers only the copies it counts: a second identical line in
/// the same file is an offender, the first is not.
#[test]
fn exemption_does_not_cover_extra_copies() {
    let rel = "src/cmd/deep_research/secret.rs";
    let line = "if std::io::stdin().is_terminal() {";
    // Each copy sits on its own line so its trimmed text matches exactly.
    let once = format!("use std::io::IsTerminal;\nfn f() {{\n{line}\n}}\n}}\n");
    assert!(offenders_in(rel, &once).is_empty(), "first copy is exempt");
    let twice = format!("use std::io::IsTerminal;\nfn f() {{\n{line}\n}}\n{line}\n}}\n}}\n");
    let offenders = offenders_in(rel, &twice);
    assert_eq!(offenders.len(), 1, "{offenders:?}");
    assert!(
        offenders[0].starts_with(&format!("{rel}:5:")),
        "{offenders:?}"
    );
}
