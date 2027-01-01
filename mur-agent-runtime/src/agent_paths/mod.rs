//! Per-agent scratch directory: `<mur_home>/tmp/<agent>`.
//!
//! One helper shared by the kernel grant (`sandbox::policy::build`), the
//! file-tool gate (`tools::fs_policy`), the child env (`TMPDIR`) and the
//! prompt. Deriving the path in one place is the point: the two grant
//! sites drifting apart is exactly the bug class this module prevents.

use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum AgentPathError {
    #[error("agent home {0} has no <mur_home>/agents ancestor")]
    NoMurHome(PathBuf),
    #[error("agent home {0} has no agent name component")]
    NoAgentName(PathBuf),
}

/// Directory name under `<mur_home>` holding every agent's scratch dir.
/// Owned by `mur_common::repo_walk`, whose `.git` walk is bounded by it.
pub use mur_common::repo_walk::SCRATCH_ROOT;

/// Unix mode for `<mur_home>/tmp`, `<mur_home>/tmp/<agent>`, and the Agent
/// Shared Area (`<mur_home>/shared`, `<mur_home>/shared/<agent>`).
#[cfg(unix)]
const SCRATCH_MODE: u32 = 0o700;

/// Env vars pointed at the scratch dir in every agent-side child.
pub const SCRATCH_ENV_KEYS: [&str; 3] = ["TMPDIR", "TMP", "TEMP"];

/// `<mur_home>/agents/<agent>` → `<mur_home>/tmp/<agent>`.
///
/// Same derivation as the artifacts grant (`parent().parent()` plus
/// `file_name()`); no canonicalization, so the result matches the
/// on-disk agent directory name exactly.
pub fn agent_scratch_dir(agent_home: &Path) -> Result<PathBuf, AgentPathError> {
    let mur_home = agent_home
        .parent()
        .and_then(Path::parent)
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| AgentPathError::NoMurHome(agent_home.to_path_buf()))?;
    let name = agent_home
        .file_name()
        .ok_or_else(|| AgentPathError::NoAgentName(agent_home.to_path_buf()))?;
    Ok(mur_home.join(SCRATCH_ROOT).join(name))
}

/// `<mur_home>/shared/` for the agent at `agent_home`: the area every agent
/// may read. Same `<mur_home>` derivation as [`agent_scratch_dir`].
pub fn shared_root(agent_home: &Path) -> Result<PathBuf, AgentPathError> {
    Ok(mur_common::paths::shared_dir(mur_home_of(agent_home)?))
}

/// `<mur_home>/skills/` for the agent at `agent_home`: the shared skill store
/// every agent may read. Read-only by default: neither gate grants a write
/// here, though a profile that declares its own write grant over it is not
/// overridden. The one source for both the sandbox read grant and the
/// file-tool read gate, so the two cannot drift (#2914). Same `<mur_home>` derivation as
/// [`agent_scratch_dir`].
pub fn skills_root(agent_home: &Path) -> Result<PathBuf, AgentPathError> {
    let mur_home = mur_home_of(agent_home)?;
    Ok(mur_common::skill::global_skills_root(mur_home))
}

/// `<mur_home>/fleets/` for the agent at `agent_home`: the fleet definitions
/// (`fleet.yaml`, `assets/`). The runtime reads them on its own
/// (`channel/delegate`), so the sandbox grants the whole tree read-only; the
/// file-tool read gate takes the same root from here so `read_file` agrees
/// with `bash` (#2995). Never a write grant from either gate: members, limits,
/// HITL pre-approvals and the `.stopped` kill-switch live there. Same
/// `<mur_home>` derivation as [`agent_scratch_dir`].
pub fn fleets_root(agent_home: &Path) -> Result<PathBuf, AgentPathError> {
    Ok(mur_home_of(agent_home)?.join(mur_common::paths::FLEETS))
}

/// `<mur_home>/shared/<agent>/` for the agent at `agent_home`: the only part
/// of the shared area it may write. `None` for an agent without a usable
/// identity — a home outside `<mur_home>/agents/<name>`, or a name that is
/// not a valid agent name (it becomes a path segment). Such an agent gets the
/// read grant only.
pub fn agent_shared_dir(agent_home: &Path) -> Option<PathBuf> {
    let mur_home = mur_home_of(agent_home).ok()?;
    let name = agent_home.file_name()?.to_str()?;
    mur_common::agent_name::validate_agent_name(name).ok()?;
    Some(mur_common::paths::agent_shared_dir(mur_home, name))
}

/// `<mur_home>/agents/<agent>` → `<mur_home>`.
fn mur_home_of(agent_home: &Path) -> Result<&Path, AgentPathError> {
    agent_home
        .parent()
        .and_then(Path::parent)
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| AgentPathError::NoMurHome(agent_home.to_path_buf()))
}

/// Create `dir` (and its parent) and force both to `0700`, also when they
/// already existed with a looser mode.
///
/// Idempotent with no writes when already prepared: `chmod` only runs on a
/// mode that differs. The runtime calls this again AFTER the seal (via
/// `SandboxPolicy::from_entitlements` when building the MCP pool), where the
/// parent `<mur_home>/tmp` is not writable — an unconditional `chmod` there
/// was the EPERM behind "scratch dir not prepared" (#1678).
pub fn ensure_scratch_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        if let Some(parent) = dir.parent() {
            tighten_to_scratch_mode(parent)?;
        }
        tighten_to_scratch_mode(dir)?;
    }
    Ok(())
}

/// Create `dir` and force it (only it, not its parents) to `0700`, also when
/// it already existed with a looser mode. Same no-write-when-prepared rule as
/// [`ensure_scratch_dir`], so the post-seal re-run never `chmod`s.
///
/// For the Agent Shared Area: every agent runs as this OS user, so `0700`
/// still lets them all read it, while other users on the machine cannot.
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    tighten_to_scratch_mode(dir)?;
    Ok(())
}

/// `chmod` `p` to [`SCRATCH_MODE`] unless it already has exactly that mode.
#[cfg(unix)]
fn tighten_to_scratch_mode(p: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let current = std::fs::metadata(p)?.permissions().mode();
    if needs_tighten(current) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(SCRATCH_MODE))?;
    }
    Ok(())
}

/// Whether a dir with st_mode `mode` must be `chmod`ed to [`SCRATCH_MODE`].
#[cfg(unix)]
fn needs_tighten(mode: u32) -> bool {
    mode & 0o777 != SCRATCH_MODE
}

/// `[("TMPDIR", dir), ("TMP", dir), ("TEMP", dir)]`.
pub fn scratch_env(dir: &Path) -> [(String, String); 3] {
    let v = dir.to_string_lossy().into_owned();
    SCRATCH_ENV_KEYS.map(|k| (k.to_string(), v.clone()))
}

/// `(MUR_RUN_OWNER, <agent>)` for a child of the agent at `agent_home`, so a
/// run it records lands in that agent's own home (#2320) rather than the
/// shared `runs/`. `None` when the home has no valid agent name.
pub fn run_owner_env(agent_home: &Path) -> Option<(String, String)> {
    let name = agent_home.file_name()?.to_str()?;
    mur_common::agent_name::validate_agent_name(name).ok()?;
    Some((
        mur_common::paths::RUN_OWNER_ENV.to_string(),
        name.to_string(),
    ))
}

/// `(MUR_COMPRESS_DIR, <mur_home>/compress-agents/<name>)` for a child of the
/// agent at `agent_home`, so an MCP server or `mur` it runs offloads to and
/// retrieves from the agent's own CCR store — the one the runtime's
/// `CompressHook` uses. `None` when the home has no valid agent name; the
/// child then falls back to the shared store, which the sandbox denies, so a
/// misconfigured home fails closed rather than leaking into a shared store.
pub fn compress_store_env(agent_home: &Path) -> Option<(String, String)> {
    let dir = mur_compress::store_path::store_dir_for_home(agent_home)?;
    Some((
        mur_compress::store_path::STORE_DIR_ENV.to_string(),
        dir.to_string_lossy().into_owned(),
    ))
}

/// Longest Unix-socket path we will hand out. macOS `sun_path` is 104 bytes
/// including the NUL; leave headroom rather than sit on the limit.
const MAX_SOCKET_PATH: usize = 100;

/// Build-tool cache defaults for an agent-side child, rooted in the agent's
/// scratch dir (#1860). `is_set` reports whether a variable is already
/// defined, so a value the caller chose is never overridden.
///
/// - `SCCACHE_DIR` / `ORT_CACHE_DIR`: the tools' own defaults live under
///   `~/Library/Caches`, which the sandbox denies.
/// - `SCCACHE_SERVER_UDS`: an sccache server already running on the machine
///   ignores a new `SCCACHE_DIR`, so the agent needs a server of its own. A
///   socket under the scratch dir is unique per agent without inventing port
///   numbers. Skipped when the user pinned a server (`SCCACHE_SERVER_PORT` or
///   `..._UDS`), or when the path would exceed the socket limit.
pub fn cache_env(dir: &Path, is_set: impl Fn(&str) -> bool) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut put = |key: &str, value: PathBuf| {
        if !is_set(key) {
            out.push((key.to_string(), value.to_string_lossy().into_owned()));
        }
    };
    put("SCCACHE_DIR", dir.join("sccache"));
    let socket = dir.join(sccache_server::SOCKET_FILE);
    let server_pinned = is_set("SCCACHE_SERVER_PORT");
    if !server_pinned && socket.as_os_str().len() <= MAX_SOCKET_PATH {
        put("SCCACHE_SERVER_UDS", socket);
    }
    put("ORT_CACHE_DIR", dir.join("ort-cache"));
    out
}

/// Everything an agent-side bash child gets from its scratch dir: the
/// `TMPDIR` family, plus build-cache defaults (#1860) that never override a
/// variable already in the runtime's own environment or in `env`.
pub fn extend_scratch_env(env: &mut Vec<(String, String)>, dir: &Path) {
    env.extend(scratch_env(dir));
    let add = cache_env(dir, |k| {
        std::env::var_os(k).is_some() || env.iter().any(|(e, _)| e == k)
    });
    env.extend(add);
}

pub mod prune;
pub mod sccache_server;

#[cfg(test)]
mod tests;
