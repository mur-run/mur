//! The terminal prompt before a `needs_approval` step of a run without a
//! channel. Runs with a channel ask through `hitl::gate` instead.

use super::*;
use crate::executor::pipeline::indented;
use mur_common::hitl::shown::inline;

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
}
