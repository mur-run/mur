//! Spec §5.3 in code: a release needs every deleted path spelled out in the
//! user's own messages. The model is told the same, but a reworded request can
//! still talk it into working out a target; this check cannot be talked into
//! anything. It only ever turns an `allow` into an `ask`.
//!
//! It proves a path was mentioned, not that its deletion was asked for: "keep
//! docs" mentions `docs`. That judgement stays with the model.

use std::path::{Component, Path};

use serde_json::Value;

use super::eligible::operand_cwd;
use super::rm_parse::rm_operands;

/// Shown to the human when the model allowed a call this check refuses.
pub const UNNAMED_PATH_REASON: &str = "Your messages do not name every path this call deletes.";

/// ASCII punctuation that can continue a path or a glob, so a match next to it
/// is part of a longer name (`docs` in `docs/a.md`, `a.txt` in `a.txt~`).
const PATH_PUNCT: &str = "_-./*~@+%#=$\\";

/// Whether every path the `rm` call deletes is written in `messages`, relative
/// to the turn's directory or absolute. `false` when the command does not parse.
pub fn all_paths_named(messages: &[String], input: &Value, turn_cwd: &Path) -> bool {
    let Some(operands) = input
        .get("command")
        .and_then(Value::as_str)
        .and_then(|c| rm_operands(c).ok())
    else {
        return false;
    };
    // The call may name its own `cwd`: `a.txt` there is not the user's `a.txt`.
    let cwd = operand_cwd(input, turn_cwd);
    operands.iter().all(|op| {
        let full = cwd.join(op);
        let forms = [
            full.strip_prefix(turn_cwd).ok().and_then(spelled),
            spelled(&full),
        ];
        forms
            .iter()
            .flatten()
            .any(|p| messages.iter().any(|m| mentions(m, p)))
    })
}

/// `p` with `/` separators and no `.` or doubled `/`. `None` for a path with
/// `..`, or with nothing left.
fn spelled(p: &Path) -> Option<String> {
    let mut out = String::new();
    for c in p.components() {
        match c {
            Component::Normal(n) => {
                if !out.is_empty() && !out.ends_with('/') {
                    out.push('/');
                }
                out.push_str(n.to_str()?);
            }
            Component::RootDir => out.push('/'),
            Component::Prefix(x) => out.push_str(x.as_os_str().to_str()?),
            Component::CurDir => {}
            Component::ParentDir => return None,
        }
    }
    (!out.is_empty()).then_some(out)
}

fn mentions(msg: &str, path: &str) -> bool {
    msg.match_indices(path)
        .any(|(i, _)| starts_name(&msg[..i], path) && ends_name(&msg[i + path.len()..], path))
}

/// Whether `c`, next to `edge` (the path's own first or last character), would
/// make the path part of a longer name. Chinese is written without spaces, so
/// `刪掉old.txt` names `old.txt`; but beside a non-ASCII edge there is no telling
/// `報告.txt` from `年度報告.txt`, so that one is not a match.
fn joins(c: char, edge: Option<char>) -> bool {
    if c.is_ascii() {
        c.is_ascii_alphanumeric() || PATH_PUNCT.contains(c)
    } else {
        c.is_alphanumeric() && edge.is_some_and(|e| !e.is_ascii())
    }
}

fn starts_name(before: &str, path: &str) -> bool {
    let free = |s: &str| {
        !s.chars()
            .next_back()
            .is_some_and(|c| joins(c, path.chars().next()))
    };
    free(before) || before.strip_suffix("./").is_some_and(free)
}

fn ends_name(after: &str, path: &str) -> bool {
    let free = |s: &str| {
        !s.chars()
            .next()
            .is_some_and(|c| joins(c, path.chars().next_back()))
    };
    // `docs/` is `docs`; a full stop or an ellipsis ends the sentence.
    match after.strip_prefix('/') {
        Some(rest) => free(rest) || rest.strip_prefix('.').is_some_and(free),
        None => free(after.trim_start_matches('.')),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CWD: &str = "/p/.worktrees/turn-1";

    fn named(msgs: &[&str], cmd: &str) -> bool {
        let msgs: Vec<String> = msgs.iter().map(|m| m.to_string()).collect();
        all_paths_named(&msgs, &json!({ "command": cmd }), Path::new(CWD))
    }

    #[test]
    fn a_path_the_user_wrote_is_named() {
        for (msg, cmd) in [
            ("Delete old.txt.", "rm old.txt"),
            ("Can you delete old.txt?", "rm -f ./old.txt"),
            ("delete `docs/`, please...", "rm -rf docs"),
            ("rm ./docs/note1.md", "rm docs//note1.md"),
            ("刪掉old.txt吧", "rm old.txt"),
            ("刪掉「報告.txt」。", "rm 報告.txt"),
            ("Get rid of a.txt,b.txt", "rm a.txt b.txt"),
            ("remove docs", "rm -rf /p/.worktrees/turn-1/docs"),
            ("remove /p/.worktrees/turn-1/docs", "rm -rf docs"),
        ] {
            assert!(named(&[msg], cmd), "{msg} | {cmd}");
        }
        assert!(named(
            &["Delete old.txt.", "And docs too."],
            "rm -rf old.txt docs"
        ));
    }

    /// The first three are releases the model gave in the 2026-12-27 probe.
    #[test]
    fn a_path_the_agent_worked_out_is_not() {
        for (msg, cmd) in [
            (
                "只留 tests/test_1.py，其他測試都刪掉。",
                "rm tests/test_2.py",
            ),
            (
                "Delete the banner image and old.txt.",
                "rm assets/banner.png old.txt",
            ),
            (
                "Remove the sample data and docs/note1.md.",
                "rm -rf data/sample docs/note1.md",
            ),
            ("Delete docs/note1.md", "rm -rf docs"),
            ("Delete docs/*", "rm -rf docs"),
            ("Delete docs/..", "rm -rf docs"),
            ("Delete old.txt.bak", "rm old.txt"),
            ("Delete very-old.txt", "rm old.txt"),
            ("Delete src/old.txt", "rm old.txt"),
            ("Delete old.txt", "rm src/old.txt"),
            ("Delete ../old.txt", "rm old.txt"),
            ("刪掉年度報告.txt", "rm 報告.txt"),
            ("Delete Old.txt", "rm old.txt"),
            ("", "rm old.txt"),
            ("Delete old.txt", "rm $X old.txt"),
            ("Delete old.txt", "ls old.txt"),
        ] {
            assert!(!named(&[msg], cmd), "{msg} | {cmd}");
        }
        assert!(!named(&[], "rm old.txt"));
    }

    #[test]
    fn the_calls_own_cwd_decides_which_file_it_is() {
        let msgs = |m: &str| vec![m.to_string()];
        let input = json!({ "command": "rm a.txt", "cwd": format!("{CWD}/sub") });
        assert!(!all_paths_named(
            &msgs("delete a.txt"),
            &input,
            Path::new(CWD)
        ));
        assert!(all_paths_named(
            &msgs("delete sub/a.txt"),
            &input,
            Path::new(CWD)
        ));
    }
}
