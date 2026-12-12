//! Whether an agent's `bash` tool would actually run `mur retrieve`.
//!
//! The compression stub names the CLI by bare name, so the shell resolves it
//! on the PATH the bash tool hands its child (`bash_env::child_path`: a vault
//! `PATH` if set, else the augmented runtime one) — not wherever the runtime
//! would find `mur` (`MUR_BIN`, beside the runtime). That PATH may carry
//! relative or empty components, which bash resolves against its working
//! directory. Both the PATH (the vault can change it) and the cwd
//! (`SessionCwd`) are per batch, so the answer is only final then.
//! [`MurCliRoute::new`] rules out, at chain build, the agents that can never
//! reach `mur`; [`MurCliRoute::runs_from`] answers for one cwd and PATH.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use mur_common::agent::{AgentProfile, SpawnMode};

use crate::sandbox::{SandboxPolicy, policy::ExecBackend};

/// File name the shell looks up for `mur`.
pub(crate) const CLI: &str = if cfg!(windows) { "mur.exe" } else { "mur" };

/// The bash route to `mur retrieve`, minus the cwd and PATH.
#[derive(Debug, Clone)]
pub struct MurCliRoute {
    spawn_any: bool,
    policy: SandboxPolicy,
    backend: Option<ExecBackend>,
}

impl MurCliRoute {
    /// The route for `profile`'s bash tool, pruned against the PATH bash
    /// would get at startup. The vault is not loaded yet, so a `PATH` secret
    /// set later cannot revive a pruned route — a wrong "no", which only
    /// costs uncompressed output.
    pub fn for_agent(profile: &AgentProfile, agent_home: &Path) -> Option<Self> {
        let path = crate::tools::bash_env::child_path(None);
        Self::new(profile, agent_home, OsStr::new(&path))
    }

    /// The route, or `None` when no cwd could make it run under
    /// `startup_path`: every component is absolute and none of them yields a
    /// `mur` the sandbox lets the agent exec. A wrong "no" costs uncompressed
    /// output; a wrong "yes" strands it, so anything cwd-dependent stays a
    /// maybe — and a kept route is still asked per batch with the live PATH.
    pub fn new(profile: &AgentProfile, agent_home: &Path, startup_path: &OsStr) -> Option<Self> {
        let route = Self {
            spawn_any: profile.entitlements.processes.spawn.mode == SpawnMode::Any,
            policy: SandboxPolicy::from_entitlements(&profile.entitlements, agent_home),
            backend: ExecBackend::current(),
        };
        let cwd_free = std::env::split_paths(startup_path).all(|d| d.is_absolute());
        (!cwd_free || route.resolves(startup_path, None)).then_some(route)
    }

    /// Would `mur` run from a bash started in `cwd` with `bash_path`? First
    /// the CLI must be on that PATH as bash resolves it there; then the
    /// sandbox must let the agent exec that resolved path, asked of the same
    /// policy the kernel seal is built from.
    pub fn runs_from(&self, cwd: &Path, bash_path: &OsStr) -> bool {
        self.resolves(bash_path, Some(cwd))
    }

    fn resolves(&self, bash_path: &OsStr, cwd: Option<&Path>) -> bool {
        let Some(cli) = find_mur_on(bash_path, cwd) else {
            return false;
        };
        if self.spawn_any {
            return true;
        }
        let cli = std::fs::canonicalize(&cli).unwrap_or(cli);
        self.policy.may_exec(self.backend, &cli)
    }
}

/// The first `mur` executable on `path`, as bash picks it: an empty
/// component means the cwd, a relative one is joined onto it. With no `cwd`
/// those components are skipped — only [`MurCliRoute::new`] asks that, and
/// only when there are none.
fn find_mur_on(path: &OsStr, cwd: Option<&Path>) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter_map(|dir| match cwd {
            _ if dir.is_absolute() => Some(dir),
            Some(cwd) => Some(cwd.join(dir)),
            None => None,
        })
        .map(|dir| dir.join(CLI))
        .find(|f| is_executable(f))
}

fn is_executable(f: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        f.is_file()
    }
}

#[cfg(test)]
#[path = "mur_route_tests.rs"]
mod tests;
