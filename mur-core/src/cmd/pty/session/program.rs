//! What a session runs, once the host-key check is made sure of.
//!
//! In an agent, `ssh` must be the pinned one the runtime hands out. In bash
//! that is a function, which a program started here would bypass.

use anyhow::{Context, Result, ensure};
use mur_common::pinned_ssh::{self, GIT_SSH_COMMAND_ENV};
use mur_common::pty_session::input;
use std::path::Path;

/// The argv to run for `cmd`. `pinned` is the runtime's
/// [`GIT_SSH_COMMAND_ENV`]; outside an agent it may be the owner's own
/// setting for git, and is ignored.
pub fn argv(
    cmd: &[String],
    in_agent: bool,
    pinned: Option<&str>,
    mur_home: &Path,
) -> Result<Vec<String>> {
    let (program, args) = cmd.split_first().context("no program to run")?;
    if !in_agent {
        return Ok(cmd.to_vec());
    }
    if !input::is_ssh(program) {
        ensure!(
            !input::mentions_ssh(cmd),
            "MUR cannot check the host key when ssh is started this way. \
             Use: mur pty start <name> -- ssh <user>@<host>"
        );
        return Ok(cmd.to_vec());
    }
    let pinned = pinned
        .filter(|p| !p.trim().is_empty())
        .context("this agent has no approved ssh setup. Request the host with ssh_request.")?;
    let mut argv = pinned_ssh::verify(pinned, mur_home).with_context(|| {
        format!(
            "{GIT_SSH_COMMAND_ENV} is not the ssh setup MUR gave this agent, so the host key \
             would not be checked. Remove a secret or export with that name, use an ssh in a \
             system directory, or restart the agent if MUR was just upgraded."
        )
    })?;
    argv.extend_from_slice(args);
    Ok(argv)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(ToString::to_string).collect()
    }

    fn pinned(extra: &[&str]) -> String {
        let mut words = v(&["/usr/bin/ssh"]);
        words.extend(
            mur_common::pinned_ssh::pinned_args("/a b/agents/x/ssh/known_hosts".as_ref()).unwrap(),
        );
        words.extend(v(extra));
        shell_words::join(words)
    }

    const HOME: &str = "/a b";

    fn refused(cmd: &[&str], pinned: Option<&str>) -> String {
        argv(&v(cmd), true, pinned, HOME.as_ref())
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn ssh_in_an_agent_runs_with_the_pins_first() {
        for program in ["ssh", "/usr/bin/ssh", "/elsewhere/ssh"] {
            let line = pinned(&[]);
            let got = argv(
                &v(&[program, "u@h", "echo  a b"]),
                true,
                Some(&line),
                HOME.as_ref(),
            )
            .unwrap();
            assert_eq!(got[0], "/usr/bin/ssh");
            assert!(got.contains(&"StrictHostKeyChecking=yes".to_owned()));
            assert_eq!(got[got.len() - 2..], ["u@h", "echo  a b"]);
        }
    }

    #[test]
    fn ssh_in_an_agent_without_exactly_our_pins_does_not_start() {
        for none in [None, Some(""), Some("  ")] {
            assert!(refused(&["ssh", "h"], none).contains("ssh_request"));
        }
        for other in ["ssh", &pinned(&["-v"])] {
            let e = refused(&["ssh", "h"], Some(other));
            assert!(
                e.contains(GIT_SSH_COMMAND_ENV) && e.contains("restart"),
                "{e}"
            );
        }
    }

    #[test]
    fn ssh_started_through_something_else_is_refused_in_an_agent() {
        let line = pinned(&[]);
        for cmd in [
            &["env", "ssh", "h"][..],
            &["bash", "-c", "ssh h"],
            &["slogin", "h"],
        ] {
            let e = refused(cmd, Some(&line));
            assert!(e.contains("cannot check the host key"), "{e}");
        }
        for cmd in [&["mosh", "h"][..], &["bash"]] {
            assert_eq!(argv(&v(cmd), true, None, HOME.as_ref()).unwrap(), v(cmd));
        }
    }

    #[test]
    fn outside_an_agent_the_command_is_left_alone() {
        for cmd in [&["ssh", "h"][..], &["env", "ssh", "h"]] {
            assert_eq!(
                argv(&v(cmd), false, Some("ssh -v"), HOME.as_ref()).unwrap(),
                v(cmd)
            );
        }
    }
}
