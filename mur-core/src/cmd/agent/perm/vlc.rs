//! `mur agent perm allow-vlc` / `deny-vlc`: the `processes.vlc` grant (#3103).

use std::io::{BufRead, Write};

use anyhow::{Result, bail};

use super::super::{load_profile_for_edit, save_profile};
use super::warn_if_running;
use crate::cmd::consent::{Consent, literal_yes};

/// Shown before every `allow-vlc`, on the prompt path and the `--yes` path.
pub(crate) const VLC_GRANT_WARNING: &str = "\
This lets the agent open videos in a VLC of its own, control playback, and see
the current frame. That VLC is separate from yours and can read only what the
agent may read. Web addresses inside a video or playlist are limited by port,
not by site name. The agent never gets VLC's password. macOS only for now.";

pub fn cmd_perm_allow_vlc(name: &str, yes: bool) -> Result<()> {
    let (path, mut profile) = load_profile_for_edit(name)?;
    if profile.entitlements.processes.vlc {
        println!("'{name}' already has vlc: on — nothing to do");
        return Ok(());
    }
    let mut err = std::io::stderr();
    writeln!(err, "{VLC_GRANT_WARNING}")?;
    approve(Consent::detect(yes), &mut std::io::stdin().lock(), &mut err)?;
    profile.entitlements.processes.vlc = true;
    save_profile(&path, &mut profile)?;
    println!("vlc: on for '{name}'");
    warn_if_running(name);
    Ok(())
}

/// Fail-closed, like `allow-pty`: no terminal and no `--yes` is a refusal, so
/// a sealed agent cannot grant itself VLC by answering its own prompt.
fn approve(consent: Consent, input: &mut dyn BufRead, output: &mut dyn Write) -> Result<()> {
    match consent {
        Consent::Yes => Ok(()),
        Consent::Impossible => bail!(
            "granting VLC control needs confirmation, but there is no terminal to ask — \
             review the warning above and re-run with --yes"
        ),
        Consent::Ask if literal_yes(input, output)? => Ok(()),
        Consent::Ask => bail!("cancelled — nothing was changed"),
    }
}

/// Narrowing, so no consent.
pub fn cmd_perm_deny_vlc(name: &str) -> Result<()> {
    let (path, mut profile) = load_profile_for_edit(name)?;
    if !profile.entitlements.processes.vlc {
        println!("'{name}' already has vlc: off — nothing to do");
        return Ok(());
    }
    profile.entitlements.processes.vlc = false;
    save_profile(&path, &mut profile)?;
    println!("vlc: off for '{name}'");
    warn_if_running(name);
    Ok(())
}

/// `vlc: false` is not serialized, so `perm show` prints it explicitly.
pub(super) fn show_line(granted: bool) -> &'static str {
    if granted { "vlc: on" } else { "vlc: off" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(c: Consent, answer: &str) -> Result<()> {
        approve(c, &mut answer.as_bytes(), &mut Vec::new())
    }

    #[test]
    fn no_terminal_refuses_even_with_yes_on_stdin() {
        let err = run(Consent::Impossible, "yes\n").unwrap_err().to_string();
        assert!(err.contains("VLC"), "{err}");
    }

    #[test]
    fn ask_needs_a_literal_yes() {
        assert!(run(Consent::Yes, "").is_ok());
        assert!(run(Consent::Ask, "yes\n").is_ok());
        for a in ["y\n", "YES\n", "\n", ""] {
            assert!(run(Consent::Ask, a).is_err(), "{a:?} approved");
        }
    }
}
