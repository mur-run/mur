//! #2715: `spawn.allowed` entries the seal drops, and MCP servers the seal
//! will not let the agent exec.
//!
//! The runtime records every spawn grant it cannot resolve in
//! `SandboxPolicy::dropped` (and, once running, in `running.lock`), but doctor
//! never read either — so an agent that lost its browser tools on every start
//! still got an all-✓ report. Both checks here judge against the policy the
//! runtime itself computes; nothing about resolution is re-derived.
//!
//! Limitation: the static check resolves bare names with doctor's own `PATH`,
//! which can differ from the one a service-managed (e.g. launchd) agent starts
//! with. When the agent is stopped, a name that only resolves in the caller's
//! shell reads ✓ here; once it runs, `running.lock` records the real drop and
//! this check reports it.

use std::path::{Path, PathBuf};

use mur_agent_runtime::sandbox::policy::{ExecBackend, SandboxPolicy};
use mur_common::LockFile;
use mur_common::agent::{DroppedGrant, SpawnEntitlement, SpawnMode};

use super::Check;

const SPAWN_VERB: &str = "spawn";

/// One `spawn` row: ✓ when nothing was dropped, otherwise ✗ naming every
/// dropped entry and its fix.
///
/// `policy` is the seal doctor computes now (catches a dead entry whether or
/// not the agent runs); `lock` is the running agent's record of what its own
/// seal dropped at start, so doctor agrees with what the kernel enforced even
/// when the two differ (e.g. a binary installed since the last restart).
pub(super) fn check(
    agent: &str,
    spawn: &SpawnEntitlement,
    policy: &SandboxPolicy,
    lock: Option<&LockFile>,
) -> Check {
    if spawn.mode == SpawnMode::Any {
        return Check::new(
            SPAWN_VERB,
            true,
            "spawn.mode is any — no allowlist to resolve",
        );
    }
    let now: Vec<&DroppedGrant> = spawn_drops(&policy.dropped).collect();
    let live: Vec<&DroppedGrant> = lock
        .and_then(|l| l.sandbox.as_ref())
        .map(|sb| spawn_drops(&sb.dropped).collect())
        .unwrap_or_default();

    if now.is_empty() && live.is_empty() {
        return Check::new(
            SPAWN_VERB,
            true,
            format!(
                "{} spawn.allowed entr(ies), all resolve to an executable",
                spawn.allowed.len()
            ),
        );
    }

    let mut parts: Vec<String> = now
        .iter()
        .map(|d| describe(agent, spawn, d, false))
        .collect();
    for d in live {
        if !now.iter().any(|n| n.path == d.path) {
            parts.push(describe(agent, spawn, d, true));
        }
    }
    Check::new(SPAWN_VERB, false, parts.join("; "))
}

fn spawn_drops(dropped: &[DroppedGrant]) -> impl Iterator<Item = &DroppedGrant> {
    dropped.iter().filter(|d| d.verb == SPAWN_VERB)
}

fn describe(agent: &str, spawn: &SpawnEntitlement, d: &DroppedGrant, live_only: bool) -> String {
    if live_only {
        return format!(
            "`{}` was dropped at the agent's last start — {}; restart with \
             `mur agent restart {agent}` and re-run doctor to see whether it still applies",
            d.path, d.reason
        );
    }
    format!(
        "`{}` dropped — {}. Fix: {}",
        d.path,
        d.reason,
        fix_for(agent, spawn, &d.path)
    )
}

/// The command that clears this drop. A `spawn.allowed` bare name found on the
/// user's `PATH` gets the absolute-path grant the seal takes literally; any
/// other dead allowlist entry gets its removal; a build-lane drop gets the
/// build-lane removal.
fn fix_for(agent: &str, spawn: &SpawnEntitlement, path: &str) -> String {
    if spawn.allowed.iter().any(|a| a == path) {
        if !path.contains(std::path::MAIN_SEPARATOR)
            && let Some(found) = find_on_path(path)
        {
            return format!(
                "`mur agent perm allow-spawn {agent} {}`, then restart the agent \
                 (or `mur agent perm deny-spawn {agent} {path}` to drop the dead entry)",
                found.display()
            );
        }
        return format!("`mur agent perm deny-spawn {agent} {path}` to remove the dead entry");
    }
    let dir_grant = spawn.allowed_dirs.iter().find(|raw| {
        mur_agent_runtime::sandbox::policy::expand_entitlement_path(raw) == Path::new(path)
    });
    if let Some(raw) = dir_grant {
        return format!("`mur agent perm deny-spawn-dir {agent} {raw}`");
    }
    "the grant was not written by this profile; restart the agent and re-run doctor".into()
}

/// First executable named `name` on the same augmented `PATH` doctor uses to
/// resolve MCP commands. Outside the sandbox by design: it answers "where is
/// the program you meant", not "can the agent run it".
fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&mur_common::exec::augmented_path_var())
        .map(|d| d.join(name))
        .find(|p| is_executable(p))
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file())
}

/// Whether the seal lets the agent exec `launch`, judged by
/// [`SandboxPolicy::exec_reach`] — the same reach the kernel backends install,
/// including the system exec dirs `Allowlist` exempts. `true` when exec is
/// unfenced or there is no backend to describe (nothing to contradict).
pub(super) fn mcp_exec_permitted(launch: &Path, policy: &SandboxPolicy) -> bool {
    let Some(backend) = ExecBackend::current() else {
        return true;
    };
    let reach = policy.exec_reach(backend);
    if reach.unrestricted {
        return true;
    }
    launch_matches(launch, &reach.files, &reach.dirs)
}

/// Whether `launch` (as written, or with symlinks resolved) is one of `files`
/// or sits under one of `dirs`. The one comparison both MCP checks make —
/// `mcp_exec_permitted` against `exec_reach()`, `mcp_spawn` against the spawn
/// allowlist — so the two cannot drift on how a launch path is matched.
pub(super) fn launch_matches(launch: &Path, files: &[PathBuf], dirs: &[PathBuf]) -> bool {
    let canon = std::fs::canonicalize(launch).unwrap_or_else(|_| launch.to_path_buf());
    [launch, canon.as_path()]
        .iter()
        .any(|p| files.iter().any(|f| f == p) || dirs.iter().any(|d| p.starts_with(d)))
}

/// Detail for an `mcp:<server>` row whose launch target the seal will refuse.
pub(super) fn mcp_exec_denied_detail(agent: &str, launch: &Path) -> String {
    format!(
        "{} exists, but the sandbox will not let the agent exec it — the server fails with \
         `Operation not permitted` and its tools never load. Fix: \
         `mur agent perm allow-spawn {agent} {}`, then restart the agent.",
        launch.display(),
        launch.display()
    )
}

/// The running agent's lock, only if its pid is alive: a stale lock from a
/// crashed run describes a seal that no longer exists.
pub(super) fn live_lock(agent_home: &Path) -> Option<LockFile> {
    let lock = mur_common::lock_file::read(&agent_home.join("running.lock")).ok()??;
    mur_common::lock_file::pid_alive(lock.pid).then_some(lock)
}
