//! `mur agent perm allow-pty` / `deny-pty`: the `processes.pty` grant
//! (spec 2026-12-06 agent-pty-entitlement, D5).

use std::io::{BufRead, Write};

use anyhow::{Result, bail};

use super::super::{load_profile_for_edit, save_profile};
use super::warn_if_running;
use crate::cmd::consent::{Consent, literal_yes};

/// Shown before every `allow-pty`, on the prompt path and the `--yes` path.
pub(crate) const PTY_GRANT_WARNING: &str = "\
A PTY lets this agent drive interactive programs it starts (tmux, script).
It cannot reach your terminals, and MUR prompts still refuse it. Grant only
to agents that test interactive tools.";

/// Shown with the grant on Linux, where PTYs come only from the broker
/// (spec 2026-12-06 D2L): programs that open `/dev/ptmx` themselves still fail.
pub(crate) const LINUX_BROKER_NOTE: &str = "\
note: on Linux the agent gets PTYs through `mur pty run`, from a broker the
runtime starts; tmux, script and expect, which open /dev/ptmx themselves,
still fail. Takes effect at the agent's next restart.";

pub fn cmd_perm_allow_pty(name: &str, yes: bool) -> Result<()> {
    let stdin = std::io::stdin();
    let changed = allow_pty(
        name,
        Consent::detect(yes),
        &mut stdin.lock(),
        &mut std::io::stderr(),
    )?;
    if changed {
        println!("pty: on for '{name}'");
        warn_if_running(name);
    } else {
        println!("'{name}' already has pty: on — nothing to do");
    }
    Ok(())
}

/// Grant `processes.pty`. `Ok(false)` when it was already on: nothing
/// widens, so nothing is asked, and an idempotent re-run keeps working.
fn allow_pty(
    name: &str,
    consent: Consent,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<bool> {
    let (path, mut profile) = load_profile_for_edit(name)?;
    if profile.entitlements.processes.pty {
        return Ok(false);
    }
    writeln!(output, "{PTY_GRANT_WARNING}")?;
    if cfg!(target_os = "linux") {
        writeln!(output, "{LINUX_BROKER_NOTE}")?;
    }
    approve(consent, input, output)?;
    profile.entitlements.processes.pty = true;
    save_profile(&path, &mut profile)?;
    Ok(true)
}

/// Fail-closed: a sealed agent holding a PTY is `Impossible` (D3), so it
/// cannot grant itself a PTY by answering its own prompt.
fn approve(consent: Consent, input: &mut dyn BufRead, output: &mut dyn Write) -> Result<()> {
    match consent {
        Consent::Yes => Ok(()),
        Consent::Impossible => bail!(
            "granting a PTY needs confirmation, but there is no terminal to ask — \
             review the warning above and re-run with --yes"
        ),
        Consent::Ask if literal_yes(input, output)? => Ok(()),
        Consent::Ask => bail!("cancelled — nothing was changed"),
    }
}

/// Narrowing, so no consent.
pub fn cmd_perm_deny_pty(name: &str) -> Result<()> {
    let (path, mut profile) = load_profile_for_edit(name)?;
    if !profile.entitlements.processes.pty {
        println!("'{name}' already has pty: off — nothing to do");
        return Ok(());
    }
    profile.entitlements.processes.pty = false;
    save_profile(&path, &mut profile)?;
    println!("pty: off for '{name}'");
    warn_if_running(name);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(c: Consent, answer: &str) -> (Result<()>, String) {
        let mut out = Vec::new();
        let r = approve(c, &mut answer.as_bytes(), &mut out);
        (r, String::from_utf8(out).unwrap())
    }

    #[test]
    fn yes_approves_without_reading() {
        let (r, out) = run(Consent::Yes, "");
        assert!(r.is_ok());
        assert!(out.is_empty());
    }

    #[test]
    fn impossible_refuses_and_names_pty_not_network() {
        let err = run(Consent::Impossible, "yes\n").0.unwrap_err().to_string();
        assert!(err.contains("PTY"), "{err}");
        assert!(!err.contains("network"), "{err}");
    }

    #[test]
    fn ask_needs_a_literal_yes() {
        assert!(run(Consent::Ask, "yes\n").0.is_ok());
        for a in ["y\n", "YES\n", "\n", ""] {
            assert!(run(Consent::Ask, a).0.is_err(), "{a:?} approved");
        }
    }

    #[test]
    fn warning_matches_the_spec_text() {
        assert!(PTY_GRANT_WARNING.contains("cannot reach your terminals"));
        assert!(PTY_GRANT_WARNING.contains("MUR prompts still refuse it"));
    }
}
