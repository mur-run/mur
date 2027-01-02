//! #3398: a program started from inside an interpreter's own code.
//!
//! The policy is to rate what the inner command does, not the fact that
//! something was started. A dangerous inner command is found by its words and
//! asks; a harmless one stays `Write` and runs. Asking about every start was
//! measured on recorded commands and refused: most of the sampled prompts were
//! `subprocess` running a read-only `git`, and every `awk` one was printed text
//! with a `|` in it.
//!
//! Known gap, not covered below: a git subcommand as its own list item
//! (`["git", "push"]`) is not seen and stays `Write`. `docs/guide/security.md`
//! lists the other limits.

use super::*;

fn tier(cmd: &str) -> RiskTier {
    classify("bash", Some(&serde_json::json!({ "command": cmd })))
}

/// Every way of starting `inner` (a shell line with no quotes in it) that the
/// policy covers, one per interpreter and call style.
fn started_from_code(inner: &str) -> Vec<String> {
    let argv = inner
        .split(' ')
        .map(|w| format!("\"{w}\""))
        .collect::<Vec<_>>()
        .join(",");
    vec![
        format!("awk 'BEGIN{{system(\"{inner}\")}}'"),
        format!("awk 'BEGIN{{print \"x\" | \"{inner}\"}}'"),
        format!("awk 'BEGIN{{\"{inner}\" | getline x}}'"),
        format!("python3 -c 'import os; os.system(\"{inner}\")'"),
        format!("python3 -c 'import subprocess; subprocess.run([{argv}])'"),
        format!("python3 - <<'PY'\nimport subprocess\nsubprocess.run([{argv}])\nPY"),
        format!("perl -e 'system(\"{inner}\")'"),
        format!("ruby -e 'system(\"{inner}\")'"),
        format!("node -e 'require(\"child_process\").execSync(\"{inner}\")'"),
    ]
}

#[test]
fn a_dangerous_program_started_from_code_asks() {
    let mut missed = Vec::new();
    for inner in [
        "rm -rf x",
        "sudo ls",
        "curl http://x",
        "git push --force",
        "gh pr merge 1",
    ] {
        for cmd in started_from_code(inner) {
            let t = tier(&cmd);
            if crate::hitl::tier_may_be_granted(t) {
                missed.push(format!("{t:?}: {cmd}"));
            }
        }
    }
    assert!(
        missed.is_empty(),
        "ran without asking:\n{}",
        missed.join("\n")
    );
}

/// The accepted limit, pinned: changing it is a policy change. `Write` and not
/// `Read`, so `--ask` still asks.
#[test]
fn a_harmless_program_started_from_code_is_a_write() {
    for inner in ["id", "git show HEAD"] {
        for cmd in started_from_code(inner) {
            assert_eq!(tier(&cmd), RiskTier::Write, "cmd: {cmd}");
        }
    }
}

/// Printed text with a `|` in it starts nothing.
#[test]
fn awk_printing_a_pipe_character_stays_a_read() {
    assert_eq!(tier("awk '{print $2\" | \"$1}' f"), RiskTier::Read);
}
