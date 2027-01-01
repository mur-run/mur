//! TUI-safe agent management for `/mcp` and `/skill` slash commands.
//!
//! The `mur agent mcp|skill` CLI handlers print to stdout and (for installs)
//! prompt on stdin — both unusable inside a raw-mode alternate screen. These
//! variants return the text to render and never touch the terminal; the
//! silent CLI helpers (`cmd_mcp_remove`, `cmd_skill_add`, `cmd_skill_remove`)
//! are reused as-is.

use anyhow::{Result, bail};
use mur_common::agent::{FilesystemEntitlement, McpServerEntry};
use mur_common::proposal::Proposal;

use crate::cmd::agent::{load_profile_for_edit, save_profile};

/// Line appended after any profile mutation: the supervisor only reads the
/// profile at startup. The restart itself is offered as a chip ([`applied`]),
/// not spelled out as a command to retype.
pub const RESTART_HINT: &str = "profile updated — restart the agent to apply";

/// Chip label for the restart a profile mutation needs.
pub const RESTART_LABEL: &str = "apply the profile change";

/// A manage command's result: text to show, plus a proposal for the chip.
pub type Managed = (String, Option<Proposal>);

/// `text` + the restart hint line, with the restart offered as a chip.
pub(super) fn applied(text: &str) -> Managed {
    (
        format!("{text}\n{RESTART_HINT}"),
        Some(Proposal::restart(RESTART_LABEL)),
    )
}

/// A read-only or usage result: no restart needed.
fn plain(text: impl Into<String>) -> Managed {
    (text.into(), None)
}

pub fn mcp_list(agent: &str) -> Result<String> {
    let (_path, profile) = load_profile_for_edit(agent)?;
    if profile.mcp_servers.is_empty() {
        return Ok("(no MCP servers configured)".into());
    }
    let mut out = String::from("MCP servers:\n");
    for s in &profile.mcp_servers {
        let pinned = if s.binary_sha256.is_some() {
            " (pinned)"
        } else {
            ""
        };
        out.push_str(&format!(
            "  {} — {} {}{}\n",
            s.name,
            s.command,
            s.args.join(" "),
            pinned
        ));
    }
    Ok(out.trim_end().to_string())
}

/// Non-interactive port of `cmd_mcp_add` (force semantics): best-effort
/// binary pin, spawn-allowlist sync, warnings folded into the returned text.
pub fn mcp_add(agent: &str, server_id: &str, command: &str, args: &[String]) -> Result<Managed> {
    mcp_add_with_network(agent, server_id, command, args, None)
}

/// [`mcp_add`] with the entry's network policy set BEFORE the probe and the
/// save, so both see the entry as it will run: a `Restricted` server is
/// probed behind the egress proxy (#1639), and the entry and its allowlist
/// land in one atomic save — there is never an on-disk moment where the entry
/// exists with no policy.
pub fn mcp_add_with_network(
    agent: &str,
    server_id: &str,
    command: &str,
    args: &[String],
    network: Option<mur_common::agent::McpServerNetwork>,
) -> Result<Managed> {
    mcp_add_with_policy(
        agent,
        server_id,
        command,
        args,
        network,
        &Policy {
            fs: &FilesystemEntitlement::default(),
            spawn: &[],
            spawn_dirs: &[],
        },
    )
}

/// Sandbox grants an MCP server needs beyond its own binary, merged in the
/// same atomic save as the entry.
pub struct Policy<'a> {
    /// Filesystem grants (vetted and created by the caller).
    pub fs: &'a FilesystemEntitlement,
    /// Programs the server itself execs (#2400). The entry's own command is
    /// granted separately; this is for what that command launches in turn.
    pub spawn: &'a [String],
    /// Build-lane dirs whose executables the server may spawn (#1639).
    pub spawn_dirs: &'a [String],
}

/// [`mcp_add_with_network`] that also merges the [`Policy`] grants the server
/// needs (filesystem, spawn programs, spawn dirs) — before the probe, since the probe is sealed from these same
/// entitlements, and in the same atomic save as the entry. Callers vet the
/// paths (`perm::reject_ungrantable_path`) and create them first: the sandbox
/// drops entitlement paths that do not exist when it seals.
pub fn mcp_add_with_policy(
    agent: &str,
    server_id: &str,
    command: &str,
    args: &[String],
    network: Option<mur_common::agent::McpServerNetwork>,
    policy: &Policy<'_>,
) -> Result<Managed> {
    let (path, mut profile) = load_profile_for_edit(agent)?;
    if profile.mcp_servers.iter().any(|s| s.name == server_id) {
        bail!("MCP server '{server_id}' already exists on '{agent}'");
    }

    let mut notes = merge_policy(&mut profile, policy);
    let (binary_sha256, resolved_path) =
        match crate::cmd::agent_mcp_pin::resolve_mcp_launch(command) {
            Ok(p) => {
                let sha = match crate::cmd::agent_mcp_pin::compute_binary_sha256(&p) {
                    Ok(h) => {
                        notes.push(format!("binary sha256 {}…", &h[..16.min(h.len())]));
                        Some(h)
                    }
                    Err(e) => {
                        notes.push(format!(
                            "warning: could not hash {} ({e}); no binary pin",
                            p.display()
                        ));
                        None
                    }
                };
                (sha, Some(p))
            }
            Err(_) => {
                notes.push(format!(
                    "warning: `{command}` not found on PATH; no binary pin"
                ));
                (None, None)
            }
        };

    profile.mcp_servers.push(McpServerEntry {
        name: server_id.to_string(),
        command: command.to_string(),
        args: args.to_vec(),
        binary_sha256,
        description_hash: None,
        publisher: None,
        installed_at: Some(chrono::Utc::now()),
        timeout_secs: None,
        network,
        compress_exempt_tools: Vec::new(),
        url: None,
        auth: None,
        requires_programs: Vec::new(),
        state_paths: Vec::new(),
        package: None,
        kind: None,
        project: None,
        extra: Default::default(),
    });
    crate::cmd::agent_mcp_pin::grant_mcp_spawn(
        &mut profile.entitlements.processes.spawn.allowed,
        command,
        resolved_path.as_deref(),
    );
    // Same gate as `mur agent mcp add`, through the same function: a slash
    // command that reports "added" for a server which cannot start produces
    // the same unbootable agent, and this path used to skip the check purely
    // because it reimplements the install rather than calling it.
    if let Some(resolved) = resolved_path.as_deref() {
        let (hash, tools) =
            crate::cmd::agent::mcp_add::probe_new_entry(agent, &profile, server_id, resolved)?;
        if let Some(e) = profile.mcp_servers.last_mut() {
            e.description_hash = Some(hash);
        }
        notes.push(format!(
            "probe ok — {tools} tool{} listed, description hash pinned",
            if tools == 1 { "" } else { "s" }
        ));
    }

    save_profile(&path, &mut profile)?;

    let mut out = format!(
        "added MCP server '{server_id}' ({command} {})",
        args.join(" ")
    );
    for n in notes {
        out.push_str(&format!("\n  {n}"));
    }
    Ok(applied(&out))
}

/// Merge every grant in `policy` into `profile`'s entitlements. One note per
/// new grant; a second call with the same policy adds nothing.
pub(super) fn merge_policy(
    profile: &mut mur_common::AgentProfile,
    policy: &Policy<'_>,
) -> Vec<String> {
    let ent = &mut profile.entitlements;
    let mut notes = merge_fs(&mut ent.filesystem, policy.fs);
    notes.extend(merge_spawn_dirs(
        &mut ent.processes.spawn.allowed_dirs,
        policy.spawn_dirs,
    ));
    notes.extend(merge_spawn(&mut ent.processes.spawn.allowed, policy.spawn));
    notes
}

/// Add each dir in `add` that the spawn-dir allowlist `dst` lacks (exact
/// match, like `perm allow-spawn-dir`). Returns one note per new grant.
pub(super) fn merge_spawn_dirs(dst: &mut Vec<String>, add: &[String]) -> Vec<String> {
    let mut notes = Vec::new();
    for dir in add {
        if !dst.contains(dir) {
            dst.push(dir.clone());
            notes.push(format!("allowed spawn under {dir}"));
        }
    }
    notes
}

/// Add each program in `add` that the spawn allowlist `dst` lacks (exact
/// match, like `perm allow-spawn`). Returns one note per new grant.
pub(super) fn merge_spawn(dst: &mut Vec<String>, add: &[String]) -> Vec<String> {
    let mut notes = Vec::new();
    for program in add {
        if !dst.contains(program) {
            dst.push(program.clone());
            notes.push(format!("allowed spawn of {program}"));
        }
    }
    notes
}

/// Add each path in `add` that `dst` lacks (exact match, like `perm`).
/// Returns one note per new grant; an empty `add` is a no-op.
pub(super) fn merge_fs(
    dst: &mut FilesystemEntitlement,
    add: &FilesystemEntitlement,
) -> Vec<String> {
    let mut notes = Vec::new();
    for (kind, have, want) in [
        ("read", &mut dst.read, &add.read),
        ("write", &mut dst.write, &add.write),
    ] {
        for p in want {
            if !have.contains(p) {
                have.push(p.clone());
                notes.push(format!("granted {kind} on {p}"));
            }
        }
    }
    notes
}

pub fn mcp_remove(agent: &str, server_id: &str) -> Result<Managed> {
    crate::cmd::agent::mcp::cmd_mcp_remove(agent, server_id)?;
    Ok(applied(&format!("removed MCP server '{server_id}'")))
}

pub fn skill_list(agent: &str) -> Result<String> {
    let (_path, profile) = load_profile_for_edit(agent)?;
    if profile.skills.is_empty() {
        return Ok("(no skills attached)".into());
    }
    let mut out = String::from("skills:\n");
    for s in &profile.skills {
        out.push_str(&format!("  {s}\n"));
    }
    Ok(out.trim_end().to_string())
}

pub fn skill_add(agent: &str, source: &str) -> Result<Managed> {
    crate::cmd::agent::skill::cmd_skill_add(agent, source)?;
    Ok(applied(&format!("installed skill from '{source}'")))
}

pub fn skill_remove(agent: &str, query: &str) -> Result<Managed> {
    crate::cmd::agent::skill::cmd_skill_remove(agent, query)?;
    Ok(applied(&format!("removed skill '{query}'")))
}

/// Usage strings shown for bad arguments.
pub const MCP_USAGE: &str =
    "usage: /mcp [list] · /mcp add <name> <command> [args…] · /mcp remove <name>";
pub const SKILL_USAGE: &str = "usage: /skill [list] · /skill add <path> (validates + installs a .yaml/.md skill into skills/<name>/skill.yaml) · /skill remove <name>";

/// Dispatch a parsed `/mcp` invocation.
pub fn run_mcp(agent: &str, args: &[String]) -> Result<Managed> {
    match args.first().map(String::as_str) {
        None | Some("list") => mcp_list(agent).map(plain),
        Some("add") if args.len() >= 3 => mcp_add(agent, &args[1], &args[2], &args[3..]),
        Some("remove") | Some("rm") if args.len() == 2 => mcp_remove(agent, &args[1]),
        _ => Ok(plain(MCP_USAGE)),
    }
}

/// Dispatch a parsed `/skill` invocation.
pub fn run_skill(agent: &str, args: &[String]) -> Result<Managed> {
    match args.first().map(String::as_str) {
        None | Some("list") => skill_list(agent).map(plain),
        Some("add") | Some("install") if args.len() == 2 => skill_add(agent, &args[1]),
        Some("remove") | Some("rm") if args.len() == 2 => skill_remove(agent, &args[1]),
        _ => Ok(plain(SKILL_USAGE)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// §4 latent bug: the hint used to carry a literal `<name>` and teach the
    /// old stop/start dance. It must now pass the same vet an agent's
    /// proposal does, and hand the restart over as a chip.
    #[test]
    fn restart_hint_is_vettable_and_offers_a_restart_chip() {
        assert!(!RESTART_HINT.contains('<'), "{RESTART_HINT}");
        let args = serde_json::json!({ "label": RESTART_LABEL, "kind": "restart" });
        assert!(mur_common::proposal::vet(&args).is_ok());
        let (text, chip) = applied("removed skill 'x'");
        assert!(text.ends_with(RESTART_HINT), "{text}");
        assert!(chip.is_some_and(|p| p.kind == mur_common::proposal::ProposalKind::Restart));
    }

    /// The fixture profile with an empty spawn policy.
    fn bare_profile() -> mur_common::AgentProfile {
        let mut p: mur_common::AgentProfile = serde_yaml::from_str(include_str!(
            "../../../../../mur-common/tests/fixtures/minimal_profile.yaml"
        ))
        .unwrap();
        p.entitlements.processes.spawn.allowed.clear();
        p.entitlements.processes.spawn.allowed_dirs.clear();
        p
    }

    /// #2400: the first-add path must carry `Policy.spawn` into the profile.
    /// Dropping that merge would bring the EPERM back for new agents while
    /// every repair-path test still passed.
    #[test]
    fn merge_policy_grants_spawn_and_dirs_once() {
        let mut p = bare_profile();
        let fs = FilesystemEntitlement::default();
        let spawn = vec!["node".to_string()];
        let dirs = vec!["/b/shell-1246".to_string()];
        let policy = Policy {
            fs: &fs,
            spawn: &spawn,
            spawn_dirs: &dirs,
        };

        let notes = merge_policy(&mut p, &policy);
        let got = &p.entitlements.processes.spawn;
        assert_eq!(got.allowed, spawn);
        assert_eq!(got.allowed_dirs, dirs);
        assert!(
            notes.iter().any(|n| n == "allowed spawn of node"),
            "{notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|n| n == "allowed spawn under /b/shell-1246"),
            "{notes:?}"
        );

        let again = merge_policy(&mut p, &policy);
        assert!(again.is_empty(), "{again:?}");
    }

    #[test]
    fn spawn_dir_is_granted_once_with_a_note() {
        let mut dirs = vec!["/keep".to_string()];
        let add = vec!["/b/shell-1246".to_string()];
        let notes = merge_spawn_dirs(&mut dirs, &add);
        assert_eq!(dirs, vec!["/keep".to_string(), "/b/shell-1246".to_string()]);
        assert_eq!(notes, vec!["allowed spawn under /b/shell-1246".to_string()]);
        assert!(merge_spawn_dirs(&mut dirs, &add).is_empty());
    }

    #[test]
    fn read_only_results_offer_no_chip() {
        assert!(plain(MCP_USAGE).1.is_none());
        assert!(run_mcp("a", &["bogus".into()]).unwrap().1.is_none());
    }
}
