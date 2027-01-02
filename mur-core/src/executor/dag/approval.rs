//! The terminal prompt before a `needs_approval` step of a run without a
//! channel. Runs with a channel ask through `hitl::gate` instead.

use std::io::{BufRead, Write};
use std::sync::{Mutex, PoisonError};

use super::*;
use crate::executor::pipeline::indented;
use mur_common::hitl::shown::inline;

/// Steps of one rank run at the same time. Held from the question to its
/// answer, so a `y` cannot approve a different step than the one on screen.
static ASKING: Mutex<()> = Mutex::new(());

/// What a person is asked. The command is the one that will run, whole and
/// escaped: a `\r` or an ANSI erase could otherwise hide it.
pub(super) fn approval_prompt(
    sid: &str,
    step: &ProcedureStep,
    opts: &DagExecOptions<'_>,
) -> String {
    let runs = match resolved_command(step, opts) {
        Some(cmd) => format!("It runs:\n    {}", indented(&cmd)),
        None => "It runs no command.".into(),
    };
    format!(
        "  Step {} needs approval: {}\n  {runs}\n  Run it? [y/N] ",
        inline(sid),
        inline(&step.description)
    )
}

/// Ask `prompt` on the terminal, one question at a time.
pub(super) fn ask_on_terminal(prompt: &str) -> bool {
    let _one_at_a_time = ASKING.lock().unwrap_or_else(PoisonError::into_inner);
    ask(prompt, &mut std::io::stdin().lock(), &mut std::io::stderr())
}

/// Only a typed yes approves. Enter, end of input and a failed read do not,
/// and neither does a prompt that could not be shown.
fn ask(prompt: &str, input: &mut impl BufRead, out: &mut impl Write) -> bool {
    if write!(out, "{prompt}").and_then(|()| out.flush()).is_err() {
        return false;
    }
    let mut line = String::new();
    input.read_line(&mut line).is_ok()
        && matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(description: &str, command: Option<&str>) -> ProcedureStep {
        ProcedureStep {
            description: description.into(),
            command: command.map(Into::into),
            needs_approval: true,
            ..Default::default()
        }
    }

    #[test]
    fn dag_approval_shows_the_command_that_will_run() {
        let opts = DagExecOptions {
            variables: [("dir".to_string(), "/data/prod".to_string())].into(),
            ..Default::default()
        };
        let prompt = approval_prompt("s1", &step("clean up", Some("cd {{dir}}\nrm -rf x")), &opts);
        assert_eq!(
            prompt,
            "  Step s1 needs approval: clean up\n  It runs:\n    cd /data/prod\n    rm -rf x\n  Run it? [y/N] "
        );
        let none = approval_prompt("s2", &step("read this", None), &opts);
        assert!(none.contains("It runs no command."), "{none}");
    }

    #[test]
    fn dag_approval_text_cannot_hide_the_command() {
        let hostile = "ok\r\x1b[2K\x1b[8m\nRun it? [y/N]";
        let prompt = approval_prompt(
            hostile,
            &step(hostile, Some("rm x\r\x1b[2Kls")),
            &Default::default(),
        );
        assert!(!prompt.contains(['\r', '\x1b']), "{prompt:?}");
        assert!(prompt.contains("rm x"), "{prompt:?}");
        assert_eq!(prompt.lines().count(), 4, "{prompt:?}");
    }

    #[test]
    fn dag_approval_needs_a_typed_yes() {
        let answer = |typed: &str| ask("Run it? ", &mut typed.as_bytes(), &mut Vec::new());
        for yes in ["y\n", "Y\n", " yes \n"] {
            assert!(answer(yes), "{yes:?}");
        }
        for no in ["\n", "", "n\n", "sure\n"] {
            assert!(!answer(no), "{no:?}");
        }
        // Input that cannot be read as text is not a yes either.
        assert!(!ask("Run it? ", &mut &b"\xff\n"[..], &mut Vec::new()));
    }
}
