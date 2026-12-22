//! Where a CCR store lives — the one place every writer and reader derives it.
//!
//! Two kinds of store:
//!
//! * **shared** — `<mur_home>/compress`, for unsandboxed callers (Claude Code's
//!   hook and MCP server, the local CLI, the gateway on a request no agent
//!   claimed).
//! * **per-agent** — `<mur_home>/compress-agents/<name>`. Deliberately NOT
//!   inside the agent's home: the sandbox leaves `agents/` readable to every
//!   agent (peers verify each other's public keys there), so a store in a home
//!   would be readable by every sibling. Under its own root the sandbox can
//!   deny the whole tree and re-allow exactly the agent's own store — on
//!   macOS with `deny file-read*`, on Linux by granting only that one dir.
//!
//! The runtime, the MCP server it spawns, the `mur` CLI run from an agent's
//! bash, and the model gateway must all agree on these paths; a disagreement
//! is a stub that silently cannot be retrieved. Hence one module, shared by all
//! of them, rather than a `join("compress")` at each call site.

use std::path::{Path, PathBuf};

use crate::RetrieveResult;
use crate::config::CompressConfig;

/// Directory name of a CCR store, under `<mur_home>` or an agent home.
pub const STORE_DIR: &str = "compress";

/// Directory under `<mur_home>` holding every per-agent store, one subdir per
/// agent name. Its own root so the sandbox can deny it whole.
pub const AGENT_STORES_DIR: &str = "compress-agents";

/// Directory under `<mur_home>` holding agent homes. Must equal
/// `mur_common::paths::AGENTS` (checked by a test; this crate does not depend
/// on `mur-common` so the gateway can use it without pulling that in).
pub const AGENTS_DIR: &str = "agents";

/// Env var naming the store a sandboxed child (MCP server, `mur` in bash)
/// writes to and reads from first. Set by the agent runtime; unset everywhere
/// else, which means "the shared store".
pub const STORE_DIR_ENV: &str = "MUR_COMPRESS_DIR";

/// Request header the agent runtime sends to a loopback model gateway, naming
/// the agent so the gateway stores that request's offloads in its store.
pub const AGENT_HEADER: &str = "x-mur-agent";

/// Request header the agent runtime sends next to [`AGENT_HEADER`], saying
/// whether that agent can open an offloaded output (`mur_retrieve` through
/// `mur-mcp-server`, or a bash that can exec `mur`). A gateway must not
/// replace a tool result with a hash the reader cannot retrieve (#2951), so
/// [`RETRIEVABLE_NO`] means "forward tool output in full".
pub const RETRIEVABLE_HEADER: &str = "x-mur-retrievable";

/// [`RETRIEVABLE_HEADER`] value: the agent has a retrieval route.
pub const RETRIEVABLE_YES: &str = "1";

/// [`RETRIEVABLE_HEADER`] value: the agent has no retrieval route.
pub const RETRIEVABLE_NO: &str = "0";

/// Whether a gateway may offload a request's tool output, given the
/// [`RETRIEVABLE_HEADER`] value it carried. Only an explicit
/// [`RETRIEVABLE_NO`] refuses: an absent or unknown value keeps today's
/// behaviour for callers that predate the header (Claude Code's hook, an
/// older runtime).
///
/// The two wrong answers are not alike. A false [`RETRIEVABLE_NO`] only
/// costs compression: the output is forwarded in full. A false
/// [`RETRIEVABLE_YES`] (or an absent header from an agent that cannot
/// retrieve) strands the output behind a hash the reader cannot open — the
/// #2951 bug — so a sender in doubt must send [`RETRIEVABLE_NO`]. Neither
/// exposes the output to anyone else: the store stays the agent's own.
pub fn may_offload(retrievable: Option<&str>) -> bool {
    retrievable.map(str::trim) != Some(RETRIEVABLE_NO)
}

/// Longest agent name accepted. Mirrors `mur_common::agent_name`.
const MAX_AGENT_NAME_LEN: usize = 64;

/// `<mur_home>/compress`.
pub fn shared_store_dir(mur_home: &Path) -> PathBuf {
    mur_home.join(STORE_DIR)
}

/// `<mur_home>/compress-agents` — the root the sandbox denies whole.
pub fn agent_stores_root(mur_home: &Path) -> PathBuf {
    mur_home.join(AGENT_STORES_DIR)
}

/// `<mur_home>/compress-agents/<agent>`, or `None` when `agent` is not a valid
/// agent name — it becomes a path segment, so it is never joined unchecked.
pub fn agent_store_dir(mur_home: &Path, agent: &str) -> Option<PathBuf> {
    is_valid_agent_name(agent).then(|| agent_stores_root(mur_home).join(agent))
}

/// The store of the agent whose home is `agent_home`
/// (`<mur_home>/agents/<name>`), or `None` when the path has no valid name or
/// no `<mur_home>` above it.
pub fn store_dir_for_home(agent_home: &Path) -> Option<PathBuf> {
    let name = agent_home.file_name()?.to_str()?;
    let agents = agent_home.parent()?;
    if agents.file_name()? != AGENTS_DIR {
        return None;
    }
    agent_store_dir(agents.parent()?, name)
}

/// Where a gateway stores a request's offloads: the named agent's store when
/// the [`AGENT_HEADER`] value is a valid name, else the shared store.
pub fn store_dir_for_agent(mur_home: &Path, agent: Option<&str>) -> PathBuf {
    agent
        .and_then(|a| agent_store_dir(mur_home, a.trim()))
        .unwrap_or_else(|| shared_store_dir(mur_home))
}

/// The store this process writes to: [`STORE_DIR_ENV`] when set, else shared.
pub fn store_dir_from_env(mur_home: &Path) -> PathBuf {
    env_store_dir().unwrap_or_else(|| shared_store_dir(mur_home))
}

/// True when this process runs inside an agent (it was handed a store).
pub fn is_agent_scoped() -> bool {
    env_store_dir().is_some()
}

fn env_store_dir() -> Option<PathBuf> {
    std::env::var_os(STORE_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Stores a retrieve looks in, first hit wins.
///
/// * Inside an agent: its own store only. The sandbox denies the shared store
///   and every sibling's, so listing them would only add failed opens.
/// * Outside: the shared store, then every agent's. The operator's own `mur
///   retrieve` (e.g. murmur's `!mur retrieve <hash>`) must find a hash quoted
///   from any agent's transcript.
pub fn retrieve_dirs(mur_home: &Path) -> Vec<PathBuf> {
    retrieve_dirs_with(mur_home, env_store_dir())
}

fn retrieve_dirs_with(mur_home: &Path, own: Option<PathBuf>) -> Vec<PathBuf> {
    match own {
        Some(own) => vec![own],
        None => {
            let mut dirs = vec![shared_store_dir(mur_home)];
            dirs.extend(existing_agent_stores(mur_home));
            dirs
        }
    }
}

/// Every `<mur_home>/compress-agents/<name>` that exists, sorted for a stable
/// search order. Unreadable entries are skipped.
fn existing_agent_stores(mur_home: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(agent_stores_root(mur_home)) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = rd
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .filter_map(|n| agent_store_dir(mur_home, &n))
        .filter(|d| d.is_dir())
        .collect();
    out.sort();
    out
}

/// Retrieve `hash` from the first of `dirs` holding it. A directory that
/// cannot be opened is skipped, not an error: a store can be removed (agent
/// deleted) between listing and opening it. The config is scoped per directory
/// (an agent store gets [`CompressConfig::for_agent_store`]), so a read never
/// opens a store with the wrong cap.
pub fn retrieve_from(
    dirs: &[PathBuf],
    cfg: &CompressConfig,
    hash: &str,
    query: Option<&str>,
) -> RetrieveResult {
    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        let dir_cfg = if is_agent_store(dir) {
            cfg.clone().for_agent_store()
        } else {
            cfg.clone()
        };
        let Ok(engine) = crate::CompressEngine::new(dir, dir_cfg) else {
            continue;
        };
        match engine.retrieve(hash, query) {
            RetrieveResult::NotFound => continue,
            hit => return hit,
        }
    }
    RetrieveResult::NotFound
}

/// True when `dir` is `<anything>/compress-agents/<valid-name>`: an agent's
/// own store, whether listed from `mur_home` or handed in via the env var.
fn is_agent_store(dir: &Path) -> bool {
    let name_ok = dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_valid_agent_name);
    let parent_ok = dir
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|p| p == AGENT_STORES_DIR);
    name_ok && parent_ok
}

/// Same rule as `mur_common::agent_name::validate_agent_name`.
fn is_valid_agent_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_AGENT_NAME_LEN
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[cfg(test)]
#[path = "store_path_tests.rs"]
mod tests;
