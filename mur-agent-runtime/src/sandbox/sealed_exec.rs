//! The seal's exec reach, captured once at seal time (sealed build-lane
//! routing §3.3, #2783).
//!
//! A policy rebuilt after the seal re-expands `allowed_dirs` into the
//! worktrees registered *now*, including ones the kernel never covered. Build
//! lane routing must not trust that: it asks the policy [`super::apply`]
//! actually installed, stored here.

use super::SandboxPolicy;
use super::policy::ExecBackend;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static SEALED: OnceLock<SealedExec> = OnceLock::new();

/// What the installed seal lets the agent exec.
#[derive(Debug, Clone)]
pub struct SealedExec {
    policy: SandboxPolicy,
    backend: Option<ExecBackend>,
}

impl SealedExec {
    /// `policy` as `backend` enforces it.
    pub fn new(policy: SandboxPolicy, backend: Option<ExecBackend>) -> Self {
        Self { policy, backend }
    }

    /// Would a program at `path` run? `path` need not exist yet: its deepest
    /// existing ancestor is canonicalized (the form the kernel checks) and
    /// the rest re-appended.
    pub fn may_exec(&self, path: &Path) -> bool {
        self.policy.may_exec(self.backend, &canonical_prefix(path))
    }
}

/// Record the policy the kernel now enforces. First call wins, like the
/// status it sits beside.
pub(super) fn record(policy: &SandboxPolicy) {
    let _ = SEALED.set(SealedExec::new(policy.clone(), ExecBackend::current()));
}

/// The installed seal, or `None` when none enforces (never applied, skipped,
/// or advisory-only). `None` means nothing restricts exec.
pub fn sealed() -> Option<&'static SealedExec> {
    SEALED.get()
}

/// Exec check against the installed seal; `true` when there is none.
pub fn sealed_may_exec(path: &Path) -> bool {
    sealed().is_none_or(|s| s.may_exec(path))
}

/// `path` with its deepest existing ancestor canonicalized.
fn canonical_prefix(path: &Path) -> PathBuf {
    let mut tail = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(canon) = std::fs::canonicalize(cur) {
            return tail.iter().rev().fold(canon, |acc, c| acc.join(c));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

#[cfg(test)]
#[path = "sealed_exec_tests.rs"]
mod tests;
