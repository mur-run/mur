//! `mur agent` subcommand dispatchers — split per resource:
//!   - lifecycle (create/list/status/stop/remove/rename)
//!   - comm      (send/card)
//!   - service   (install-service)
//!   - stats     (stats/logs)
//!   - export    (cmd_export)
//!   - perm      (cmd_perm_*)
//!   - mcp       (cmd_mcp_*, McpAddPin)
//!   - skill     (cmd_skill_*)
//!   - prompt    (cmd_prompt_*)
//!   - secret    (cmd_secret_*)
//!
//! This module re-exports the public entry points so `crate::cmd::agent::*`
//! continues to resolve from main.rs and `crate::agent_admin`.
//!
//! P0a: just `create`.
// TODO(Q-B): `mur agent rekey <name>` — regenerate identity keypair and
// re-register with commander. Blocked on user decision in spec § 13.
// If accepted, keep UUID stable; only rotate pubkey + notify peers.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use mur_common::{AgentProfile as _AgentProfile, LockFile};

pub mod addon;
mod apply;
pub(crate) mod attest;
pub mod channel_import;
pub mod cli;
mod comm;
mod doctor;
mod doctor_bash_ceiling;
mod doctor_human_identity;
mod doctor_mcp;
mod doctor_no_delete;
mod doctor_reload;
mod doctor_trusted_peers;
mod effort;
pub mod export;
mod hitl_baseline;
mod hitl_eval;
mod hitl_memory;
pub(crate) mod hitl_pending;
mod hitl_releases;
mod hitl_reviewer;
mod hub;
pub(crate) mod install;
pub mod lifecycle;
pub mod mcp;
pub mod mcp_add;
pub mod mcp_discover;
pub mod mcp_login;
pub mod mcp_network;
pub mod mcp_registry;
pub mod network_view;
pub mod start;
mod startup_error;
mod who;
// Items exported for the Hub GUI (mur-hub-gui crate) — not used from the
// mur binary itself, so suppress dead_code for the binary target.
#[allow(dead_code)]
pub mod mcp_remote;
pub mod model_resolve;
mod override_cmd;
#[allow(dead_code)] // `Issuer::Hub` and the `Prepared` getters are Hub-only.
mod override_restart;
pub use override_cmd::{cmd_restart_override, cmd_start_override};
// The startup-override orchestrator, exported for the Hub GUI (Hub spec
// §Orchestrator). The `mur` binary never names these, so silence the
// lib+bin split's unused warnings, as above.
#[allow(unused_imports)]
pub use override_restart::{
    AlwaysYes, Cleanup, Issuer, JobGate, Mode, NOTHING_CHANGED, NormalRestart, OverrideOutcome,
    OverrideRequest, Prepared, PublishPermit, Step, banner, outcome_text, override_restart,
    prepare, restart_normally, step_text, withdraw_on_quit,
};
#[allow(unused_imports)]
pub use restart::{CliLauncher, Launcher, POST_KILL_WAIT, RestartNote, StopFailed};
mod peers;
mod perm;
pub mod perm_view;
mod prompt;
mod reconnect;
mod restart;
mod restart_confirm;
mod routing;
mod scratch_check;
pub(crate) mod secret;
mod service;
mod service_migrate;
pub mod skill;
pub(crate) mod skill_assets;
pub mod skill_bundle;
pub mod skill_github;
pub mod skill_install_pack;
pub mod skill_registry_add;
pub mod skill_remote;
pub mod skill_signer_trust;
pub mod skill_verify;
mod snapshot;
mod ssh;
pub mod stale;
pub mod stats;

// `pub use` re-exports for the public CLI dispatch API. The lib crate doesn't
// reference these names internally; consumers (main.rs, agent_admin) reach them
// via `crate::cmd::agent::cmd_*`. Rustc still flags them as `unused_imports`
// under the lib+bin compilation split — silenced here.
#[allow(unused_imports)]
pub use apply::cmd_agent_apply;
#[allow(unused_imports)]
pub use cli::cmd_cli;
pub use comm::{cmd_card, cmd_dial, cmd_send};
#[allow(unused_imports)]
pub use doctor::cmd_doctor;
pub use effort::cmd_effort;
#[allow(unused_imports)]
pub use export::cmd_export;
pub use hitl_baseline::cmd_hitl_baseline;
pub use hitl_eval::cmd_hitl_eval;
pub use hitl_memory::{cmd_hitl_forget, cmd_hitl_list};
pub use hitl_pending::{cmd_hitl_approve, cmd_hitl_deny, cmd_hitl_pending};
pub use hitl_releases::cmd_hitl_releases;
pub use hitl_reviewer::{cmd_hitl_undo, cmd_reviewer_status};
// Exported for the Hub GUI; the `mur` binary never names these.
#[allow(unused_imports)]
pub use hitl_reviewer::{
    ReviewerOverview, ReviewerTrip, reviewer_overview, set_reviewer_mode, undo_open_release,
};
#[allow(unused_imports)]
pub use hub::cmd_migrate_to_hub;
#[allow(unused_imports)]
pub use install::{cmd_inspect, cmd_install, cmd_uninstall};
#[allow(unused_imports)]
pub use lifecycle::{cmd_create, cmd_list, cmd_remove, cmd_rename, cmd_status, cmd_stop};
#[allow(unused_imports)]
pub use mcp::{cmd_mcp_list, cmd_mcp_remove, cmd_mcp_rename, cmd_mcp_set_enabled};
#[allow(unused_imports)]
pub use mcp_add::{McpAddPin, cmd_mcp_add};
#[allow(unused_imports)]
pub use mcp_network::cmd_mcp_set_network;
#[allow(unused_imports)]
pub use peers::cmd_peers;
#[allow(unused_imports)]
pub use perm::{
    cmd_perm_allow_host, cmd_perm_allow_port, cmd_perm_allow_pty, cmd_perm_allow_read,
    cmd_perm_allow_spawn, cmd_perm_allow_spawn_dir, cmd_perm_allow_vlc, cmd_perm_allow_write,
    cmd_perm_clear_tool, cmd_perm_deny_host, cmd_perm_deny_path, cmd_perm_deny_port,
    cmd_perm_deny_pty, cmd_perm_deny_spawn, cmd_perm_deny_spawn_dir, cmd_perm_deny_vlc,
    cmd_perm_list_hosts, cmd_perm_list_paths, cmd_perm_list_ports, cmd_perm_list_tools,
    cmd_perm_no_delete_path, cmd_perm_remove_path, cmd_perm_reseal, cmd_perm_set_intent_check,
    cmd_perm_set_limit, cmd_perm_set_mode, cmd_perm_set_tool, cmd_perm_show, grant_read,
    grant_spawn, grant_spawn_dir,
};
pub(crate) use perm::{grant_port, reject_ungrantable_path, warn_if_running};
pub use ssh::{
    AllowArgs as SshAllowArgs, RevokeArgs as SshRevokeArgs, cmd_ssh_allow, cmd_ssh_list,
    cmd_ssh_revoke,
};
/// The SSH setup implementation the Hub calls (SSH setup spec, Goal 6).
#[allow(unused_imports)] // Read by mur-hub-gui, not the bin crate.
pub use ssh::{setup as ssh_setup, status as ssh_status};
// Only `cli::perm_hint_tests` (bin crate) reads it.
#[allow(unused_imports)]
pub(crate) use perm::reseal_summary;
#[allow(unused_imports)]
pub(crate) use prompt::prompt_path_for;
#[allow(unused_imports)]
pub use prompt::{cmd_prompt_edit, cmd_prompt_set, cmd_prompt_show};
#[allow(unused_imports)]
pub use reconnect::cmd_agent_reconnect;
pub(crate) use restart::restart_quiet;
#[allow(unused_imports)]
pub use restart::{cmd_restart, restart_stale_excluding};
pub use routing::cmd_routing;
#[allow(unused_imports)]
pub use secret::{cmd_secret_delete, cmd_secret_list, cmd_secret_set};
#[allow(unused_imports)]
pub use service::cmd_install_service;
pub(crate) use service::installed_service;
pub(crate) use service_migrate::unguarded as unguarded_services;
#[allow(unused_imports)]
pub use skill::{
    cmd_skill_add, cmd_skill_convert, cmd_skill_list, cmd_skill_remove, cmd_skill_set_enabled,
    cmd_skill_show,
};
#[allow(unused_imports)]
pub use snapshot::{cmd_snapshot_pull, cmd_snapshot_show};
pub use start::cmd_start;
#[allow(unused_imports)]
pub use stats::{cmd_logs, cmd_stats};
pub use who::cmd_who;
mod pending;
mod queue_cmd;
mod turn;
#[allow(unused_imports)]
pub use turn::{cmd_turn_list, cmd_turn_undo};
pub mod wizard;
#[allow(unused_imports)]
pub use pending::{cmd_pending_act, cmd_pending_list};
mod trash;
#[allow(unused_imports)]
pub use queue_cmd::{
    cmd_queue_cancel, cmd_queue_list, cmd_queue_pause, cmd_queue_resume, cmd_queue_retry,
};
#[allow(unused_imports)]
pub use trash::{cmd_trash_empty, cmd_trash_list, cmd_trash_now, cmd_trash_restore};

// ─── Shared helpers used across submodules ─────────────────────────

pub fn resolve_mur_home() -> Result<PathBuf> {
    mur_common::home::mur_home_or_err()
}

pub(super) fn resolve_bin_dir() -> Result<PathBuf> {
    match mur_common::agent_bin::bin_dir() {
        Some(dir) => Ok(dir),
        None => bail!("cannot resolve bin dir"),
    }
}

pub(crate) fn resolve_runtime_target() -> PathBuf {
    if let Some(v) = std::env::var_os("MUR_AGENT_RUNTIME_BIN") {
        return PathBuf::from(v);
    }
    let runtime_filename = if cfg!(windows) {
        "mur-agent-runtime.exe"
    } else {
        "mur-agent-runtime"
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bundle) = runtime_target_in_bundle(&exe, runtime_filename)
            && bundle.exists()
        {
            return bundle;
        }
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(runtime_filename);
            if candidate.exists() {
                return candidate;
            }
        }
    }
    PathBuf::from(runtime_filename)
}

pub(super) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or("tmp")
    ));
    fs::write(&tmp, bytes).with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

/// If `exe` lives inside a macOS `.app` bundle's `Contents/MacOS` directory,
/// return the sibling runtime path. Returns `None` otherwise. Pure (testable).
pub(crate) fn runtime_target_in_bundle(
    exe: &std::path::Path,
    runtime_filename: &str,
) -> Option<PathBuf> {
    let dir = exe.parent()?;
    if dir.file_name().and_then(|s| s.to_str()) != Some("MacOS") {
        return None;
    }
    if dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        != Some("Contents")
    {
        return None;
    }
    Some(dir.join(runtime_filename))
}

/// Liveness probe for a pid. Delegates to the canonical implementation in
/// `mur_common::lock_file` so stop/remove/rename guards share the same logic
/// as classify().
pub(super) fn pid_alive(pid: u32) -> bool {
    mur_common::lock_file::pid_alive(pid)
}

pub(crate) fn load_profile_for_edit(name: &str) -> Result<(PathBuf, _AgentProfile)> {
    load_profile_at(&resolve_mur_home()?, name)
}

/// `load_profile_for_edit` under an explicit MUR home, for callers that were
/// handed one (Hub's SSH commands) and must not read `MUR_HOME` instead.
pub(crate) fn load_profile_at(mur_home: &Path, name: &str) -> Result<(PathBuf, _AgentProfile)> {
    let path = mur_home.join("agents").join(name).join("profile.yaml");
    if !path.exists() {
        bail!("agent '{name}' not found");
    }
    let yaml = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let profile: _AgentProfile =
        serde_yaml_ng::from_str(&yaml).with_context(|| format!("parse {}", path.display()))?;
    Ok((path, profile))
}

/// Mirror the resolved `model_ref` registry entry back into the legacy
/// `model:` block so the two cannot disagree.
///
/// `model_ref` wins at runtime (`mur_common::model::resolve_model_refs`); the
/// `model:` block is only the fallback for a profile that has no ref. But every
/// writer of `model_ref` left the old block untouched, so profiles accumulated
/// a provider / model id that named an endpoint the agent had not dialled in
/// months — 10 of 27 installed agents disagreed, three of them across
/// providers (a block reading `anthropic` for an agent dialling a local
/// openai-compatible endpoint), and during #938 that stale block sent the
/// investigation after a provider-dispatch bug that did not exist (#940).
///
/// Best-effort: an unreadable registry or an unknown ref leaves the profile
/// exactly as it was. This heals a profile on its next save; it never blocks one.
fn sync_model_block(profile: &mut _AgentProfile, reg: &mur_common::model::ModelRegistry) {
    let Some(key) = profile.model_ref.as_deref() else {
        return;
    };
    let Some(entry) = reg.models.get(key) else {
        return;
    };
    profile.model.provider = entry.provider.clone();
    profile.model.name = entry.model.clone();
}

fn sync_model_block_from_disk(profile: &mut _AgentProfile) {
    if profile.model_ref.is_none() {
        return;
    }
    if let Ok(reg) = mur_common::model::ModelRegistry::default_path()
        .and_then(|p| mur_common::model::ModelRegistry::load_from(&p))
    {
        sync_model_block(profile, &reg);
    }
}

pub(crate) fn save_profile(path: &Path, profile: &mut _AgentProfile) -> Result<()> {
    save_profile_pinned(path, profile).map(|_| ())
}

/// [`save_profile`], returning whether the entitlement pin now matches what
/// was written. A caller that must not leave a written-but-unpinned profile
/// (the agent would refuse to start) rolls back on `false`.
pub(crate) fn save_profile_pinned(path: &Path, profile: &mut _AgentProfile) -> Result<bool> {
    let _lock = crate::store::entitlements_pin::lock_for_profile(path)?;
    save_profile_under_lock(path, profile)
}

/// [`save_profile_pinned`] for a caller that already holds this agent's
/// profile lock across its whole load–edit–save (`mur agent ssh`). The guard
/// is the proof: the lock is not reentrant, so taking it again would wait on
/// itself.
pub(crate) fn save_profile_pinned_held(
    path: &Path,
    profile: &mut _AgentProfile,
    _held: &mur_common::entitlements_pin::ProfileLock,
) -> Result<bool> {
    save_profile_under_lock(path, profile)
}

fn save_profile_under_lock(path: &Path, profile: &mut _AgentProfile) -> Result<bool> {
    let on_disk: Option<_AgentProfile> = fs::read_to_string(path)
        .ok()
        .and_then(|y| serde_yaml_ng::from_str(&y).ok());
    crate::store::entitlements_pin::refuse_stale_entitlements(path, on_disk.as_ref(), profile)?;

    // Fail-closed guard (#717): a profile save must never *introduce* a skill
    // ref that does not resolve to an installed skill under the agent dir.
    // Only newly-added refs (relative to the profile currently on disk) are
    // validated, so unrelated edits to a profile that already carries a
    // legacy dangling ref still save.
    if let Some(agent_dir) = path.parent() {
        let prior: std::collections::HashSet<String> = on_disk
            .as_ref()
            .map(|p| p.skills.iter().cloned().collect())
            .unwrap_or_default();
        let added: Vec<String> = profile
            .skills
            .iter()
            .filter(|s| !prior.contains(s.as_str()))
            .cloned()
            .collect();
        skill::validate_skill_refs(agent_dir, &added)?;
    }

    // #712: entitlements on disk before this write, for the pin advance below.
    let prior_ents = on_disk.map(|p| p.entitlements);

    sync_model_block_from_disk(profile);
    profile.updated_at = chrono::Utc::now().to_rfc3339();
    let yaml = serde_yaml_ng::to_string(profile).context("serialize profile.yaml")?;
    write_atomic(path, yaml.as_bytes())?;
    let pinned = crate::store::entitlements_pin::advance_entitlements_pin(
        path,
        prior_ents.as_ref(),
        &profile.entitlements,
    );

    // Version gate: when the agents git repo is active, commit this change.
    // Best-effort — a commit failure never fails the primary save.
    if let Some(agent_dir) = path.parent()
        && let Some(agents_root) = agent_dir.parent()
        && let Some(agent_name) = agent_dir.file_name().and_then(|n| n.to_str())
        && agents_root.join(".git").exists()
    {
        match crate::store::versioned::agent::VersionedAgentStore::open(agents_root) {
            Ok(mut vs) => {
                if let Err(e) = vs.commit_existing_profile(agent_name, "updated") {
                    tracing::warn!(
                        agent = %agent_name,
                        error = %e,
                        "versioned agent commit failed"
                    );
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to open versioned agent store for commit");
            }
        }
    }

    Ok(pinned)
}

/// Used by stop/remove/rename to refuse mutation when the supervisor is alive.
pub(super) fn refuse_if_running(agent_home: &Path, name: &str) -> Result<()> {
    let lock_path = agent_home.join("running.lock");
    if !lock_path.exists() {
        return Ok(());
    }
    let bytes = fs::read(&lock_path).with_context(|| format!("read {}", lock_path.display()))?;
    if let Ok(lock) = serde_json::from_slice::<LockFile>(&bytes)
        && pid_alive(lock.pid)
    {
        bail!("agent '{name}' is running; stop it first");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn bundle_runtime_resolves_from_macos_dir() {
        // Hub exe inside a .app → runtime sibling in Contents/MacOS.
        let exe = Path::new("/Applications/MUR Hub.app/Contents/MacOS/mur-hub-gui");
        let got = runtime_target_in_bundle(exe, "mur-agent-runtime");
        assert_eq!(
            got.as_deref(),
            Some(Path::new(
                "/Applications/MUR Hub.app/Contents/MacOS/mur-agent-runtime"
            ))
        );
    }

    #[test]
    fn non_bundle_path_returns_none() {
        let exe = Path::new("/opt/homebrew/bin/mur");
        assert_eq!(runtime_target_in_bundle(exe, "mur-agent-runtime"), None);
    }
    /// #940: `model_ref` is what the runtime resolves; the legacy `model:` block
    /// is only a fallback for a profile that has none. Every writer of
    /// `model_ref` left the old block alone, so 10 of 27 installed agents
    /// disagreed — and a human reading profile.yaml to answer "which model is
    /// this agent on" got a provider, a model id, and an endpoint that were all
    /// wrong.
    #[test]
    fn a_saved_profile_cannot_name_a_model_it_does_not_use() {
        use mur_common::model::{ModelEntry, ModelRegistry};

        let mut reg = ModelRegistry::default();
        reg.models.insert(
            "omlx".into(),
            ModelEntry {
                provider: "openai".into(),
                model: "Qwen3.5-4B-MLX-4bit".into(),
                ..Default::default()
            },
        );

        let mut p = _AgentProfile::default_for_tests();
        // The exact drift observed in the field.
        p.model.provider = "anthropic".into();
        p.model.name = "claude-sonnet-4-6".into();
        p.model_ref = Some("omlx".into());

        sync_model_block(&mut p, &reg);
        assert_eq!(p.model.provider, "openai");
        assert_eq!(p.model.name, "Qwen3.5-4B-MLX-4bit");
        assert_eq!(p.model_ref.as_deref(), Some("omlx"), "the ref still rules");
    }

    /// Fail-open, both ways: no ref means the block IS the source of truth, and
    /// a ref the registry has never heard of must not blank out the fallback.
    #[test]
    fn an_unresolvable_ref_leaves_the_block_untouched() {
        use mur_common::model::ModelRegistry;
        let reg = ModelRegistry::default();

        let mut p = _AgentProfile::default_for_tests();
        p.model.provider = "anthropic".into();
        p.model.name = "claude-opus-4-7".into();

        let mut no_ref = p.clone();
        no_ref.model_ref = None;
        sync_model_block(&mut no_ref, &reg);
        assert_eq!(no_ref.model.name, "claude-opus-4-7");

        let mut dangling = p.clone();
        dangling.model_ref = Some("never_registered".into());
        sync_model_block(&mut dangling, &reg);
        assert_eq!(dangling.model.name, "claude-opus-4-7");
    }
}
