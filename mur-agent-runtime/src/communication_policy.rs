//! sends_to (intent filter) and accepts_from (authoritative security boundary).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub fn sends_to_allows(list: &[String], peer: &str) -> bool {
    list.iter().any(|p| glob_match(p, peer))
}

pub fn accepts_from_allows(list: &[String], caller: &str) -> bool {
    list.iter().any(|p| glob_match(p, caller))
}

fn glob_match(pattern: &str, s: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    match glob::Pattern::new(pattern) {
        Ok(p) => p.matches(s),
        Err(_) => pattern == s,
    }
}

/// Given an agents directory, return the name whose running.lock's pid matches.
/// `None` means no live lock names that pid. That is not proof the caller is
/// the user: a peer can delete its own lock (#2689).
pub fn resolve_caller_name(agents_dir: &Path, caller_pid: u32) -> Option<String> {
    running_agents(agents_dir).remove(&caller_pid)
}

/// pid → agent name for every agent under `agents_dir` whose running.lock
/// names a live pid. The name is the agent's directory name (the canonical
/// slug), never the `name` field inside its own peer-writable lock. One
/// unreadable entry never hides the rest.
///
/// Liveness is `pid_alive`, deliberately NOT `lock_file::is_stale`: that
/// probe opens the sibling's sentinel read+write, which the sandbox denies
/// inside a sibling's home — the error would read as "stale", drop the
/// sibling from this map, and let its requests through as the user.
pub(crate) fn running_agents(agents_dir: &Path) -> HashMap<u32, String> {
    let mut out = HashMap::new();
    // A pid two lock files both claim: at most one is telling the truth, and
    // the lock is peer-writable, so neither is believed. The pid then reads
    // as an unnamed runtime in `identify`, which refuses it (#2689).
    let mut claimed_twice = std::collections::HashSet::new();
    let Ok(entries) = std::fs::read_dir(agents_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let lock_path = entry.path().join("running.lock");
        let Ok(Some(lock)) = mur_common::lock_file::read(&lock_path) else {
            continue;
        };
        if !mur_common::lock_file::pid_alive(lock.pid) {
            continue;
        }
        // Name the peer by its directory, not `lock.name`: the lock is
        // writable by the agent that owns it, so its `name` is peer-controlled
        // and could claim another agent's identity (#2497). A non-UTF-8
        // directory name is kept (lossily) rather than skipped: a skipped
        // agent's pid would walk up to pid 1 and be read as the user, while
        // a lossy name still identifies it as an agent no allowlist names.
        let name = entry.file_name().to_string_lossy().into_owned();
        if out.insert(lock.pid, name).is_some() {
            claimed_twice.insert(lock.pid);
        }
    }
    for pid in claimed_twice {
        out.remove(&pid);
    }
    out
}

/// Whether a process name (kernel `comm`, truncated to 15 bytes) is an agent
/// runtime: the multi-call binary itself, or one of its per-agent symlinks
/// (`mur_agent_<name>`). Which of the two the kernel reports differs by OS.
pub(crate) fn is_runtime_comm(comm: &str) -> bool {
    comm.starts_with("mur-agent-runt") || comm.starts_with("mur_agent_")
}

/// Who is on the other end of an A2A socket connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    /// This agent, or a process it spawned (tools, the MCP shim).
    SelfAgent,
    /// Another running agent, or a process that agent spawned.
    Agent(String),
    /// Not descended from any running agent: the user's CLI / GUI. Only
    /// returned when the walk reached the top of the tree (pid 0/1) — an
    /// established non-agent lineage, never a lookup that gave up.
    User,
    /// The peer's pid, or some ancestor's parent, could not be read (no peer
    /// credential, a sealed procfs with no oracle, a pid that exited
    /// mid-walk), or the walk ran out of depth. Lineage is unknown, so a
    /// restricted `accepts_from` must refuse it.
    Unknown,
}

/// Name the caller by walking the peer's process lineage, nearest first,
/// until it meets a running agent. The walk (not a bare pid match) is the
/// point: a request from a tool agent B spawned must count as B, or B could
/// reach anyone by shelling out.
///
/// A failed parent lookup is `Unknown`, not `User`: `admits` waves `User`
/// through unconditionally, so reading "could not tell" as "the user" would
/// let a peer's child past a restricted `accepts_from` whenever lineage is
/// unreadable.
///
/// `running` is built from peer-writable lock files, so absence from it is not
/// proof that a process is not an agent: a peer can delete its lock or point
/// its `pid` elsewhere. `is_runtime` is the check the peer cannot edit — the
/// kernel's name for the ancestor. A runtime that `running` does not name is
/// `Unknown`, never skipped on the way up to `User` (#2689).
///
/// `is_runtime` answers `None` when the name cannot be read. That is
/// `Unknown` too: an ancestor of unknown identity could be a runtime with its
/// lock deleted, so the walk cannot vouch for the lineage past it.
///
/// Known limit: a process that daemonizes (double-fork, reparented to pid 1)
/// has no lineage left and reads as `User`. Closing that needs a credential
/// on the wire, not a better walk.
pub fn identify_probing(
    peer_pid: Option<u32>,
    self_pid: u32,
    running: &HashMap<u32, String>,
    parent: impl Fn(u32) -> Option<u32>,
    is_runtime: impl Fn(u32) -> Option<bool>,
) -> Caller {
    let Some(mut cur) = peer_pid.filter(|p| *p != 0) else {
        return Caller::Unknown;
    };
    for _ in 0..crate::hitl::shim_ticket::MAX_LINEAGE_DEPTH {
        if cur == self_pid {
            return Caller::SelfAgent;
        }
        if let Some(name) = running.get(&cur) {
            return Caller::Agent(name.clone());
        }
        match is_runtime(cur) {
            Some(false) => {}
            // An agent runtime its own lock file does not vouch for, or a
            // process whose name could not be read and so might be one.
            Some(true) | None => return Caller::Unknown,
        }
        match parent(cur) {
            Some(p) if p > 1 && p != cur => cur = p,
            // Reached init / the root: lineage established, no agent in it.
            Some(p) if p <= 1 => return Caller::User,
            // Self-parented or unreadable: lineage is not established.
            _ => return Caller::Unknown,
        }
    }
    Caller::Unknown
}

/// [`identify_probing`] with no runtime probe: lineage tests drive a fake
/// tree, where there is no kernel to ask.
#[cfg(test)]
pub fn identify(
    peer_pid: Option<u32>,
    self_pid: u32,
    running: &HashMap<u32, String>,
    parent: impl Fn(u32) -> Option<u32>,
) -> Caller {
    identify_probing(peer_pid, self_pid, running, parent, |_| Some(false))
}

/// Decide whether `caller` may use this agent's socket.
///
/// `accepts_from` names peer agents; the user and the agent itself are never
/// subject to it (it is a peer boundary, and refusing the owner would lock
/// them out of their own agent). An unidentifiable caller is admitted only
/// when the list admits everyone — fail closed as soon as it narrows.
pub fn admits(accepts_from: &[String], caller: &Caller) -> Result<(), String> {
    match caller {
        Caller::SelfAgent | Caller::User => Ok(()),
        Caller::Agent(name) if accepts_from_allows(accepts_from, name) => Ok(()),
        Caller::Agent(name) => Err(format!(
            "communication denied: agent '{name}' is not in this agent's accepts_from"
        )),
        Caller::Unknown if accepts_from.iter().any(|p| p == "*") => Ok(()),
        Caller::Unknown => Err(
            "communication denied: caller could not be identified and accepts_from is restricted"
                .into(),
        ),
    }
}

/// The accepts_from gate as the unix socket transport applies it: once per
/// connection, at accept time.
#[derive(Debug, Clone)]
pub struct AcceptPolicy {
    pub accepts_from: Vec<String>,
    pub agents_dir: PathBuf,
    pub self_pid: u32,
}

impl AcceptPolicy {
    /// The policy a member serves its socket with. Callers are named from
    /// the member's own `<mur_home>/agents`, never from the caller's home
    /// (#2555).
    pub fn for_member(mur_home: &Path, accepts_from: Vec<String>, self_pid: u32) -> Self {
        Self {
            accepts_from,
            agents_dir: mur_home.join("agents"),
            self_pid,
        }
    }

    pub fn check(&self, peer_pid: Option<u32>) -> Result<Caller, String> {
        self.check_probing(
            peer_pid,
            crate::hitl::shim_ticket::parent_of,
            crate::hitl::shim_ticket::is_agent_runtime,
        )
    }

    /// [`check`](Self::check) with the process lookups injected, so tests can
    /// drive the whole decision through a failing lookup.
    fn check_probing(
        &self,
        peer_pid: Option<u32>,
        parent: impl Fn(u32) -> Option<u32>,
        is_runtime: impl Fn(u32) -> Option<bool>,
    ) -> Result<Caller, String> {
        // `*` admits every caller, so skip the directory scan entirely.
        if self.accepts_from.iter().any(|p| p == "*") {
            return Ok(Caller::Unknown);
        }
        let running = running_agents(&self.agents_dir);
        let caller = identify_probing(peer_pid, self.self_pid, &running, parent, is_runtime);
        admits(&self.accepts_from, &caller).map(|()| caller)
    }

    #[cfg(test)]
    fn check_with(
        &self,
        peer_pid: Option<u32>,
        parent: impl Fn(u32) -> Option<u32>,
    ) -> Result<Caller, String> {
        self.check_probing(peer_pid, parent, |_| Some(false))
    }

    /// True only when the peer is this agent or a process it spawned (its
    /// MCP shim). Unlike [`check`](Self::check) this never short-circuits on
    /// `*`: an open `accepts_from` lets any agent talk to this one, never run
    /// its tools (#2488).
    pub fn is_self(&self, peer_pid: Option<u32>) -> bool {
        self.is_self_probing(
            peer_pid,
            crate::hitl::shim_ticket::parent_of,
            crate::hitl::shim_ticket::is_agent_runtime,
        )
    }

    /// The peer agent on the other end, if lineage names one. Unlike
    /// [`check`](Self::check) this never short-circuits on `*`. Used to let a
    /// task's submitter follow and stop that task (#2488).
    pub fn peer_agent(&self, peer_pid: Option<u32>) -> Option<String> {
        self.peer_agent_probing(
            peer_pid,
            crate::hitl::shim_ticket::parent_of,
            crate::hitl::shim_ticket::is_agent_runtime,
        )
    }

    fn peer_agent_probing(
        &self,
        peer_pid: Option<u32>,
        parent: impl Fn(u32) -> Option<u32>,
        is_runtime: impl Fn(u32) -> Option<bool>,
    ) -> Option<String> {
        let running = running_agents(&self.agents_dir);
        match identify_probing(peer_pid, self.self_pid, &running, parent, is_runtime) {
            Caller::Agent(name) => Some(name),
            _ => None,
        }
    }

    fn is_self_probing(
        &self,
        peer_pid: Option<u32>,
        parent: impl Fn(u32) -> Option<u32>,
        is_runtime: impl Fn(u32) -> Option<bool>,
    ) -> bool {
        let running = running_agents(&self.agents_dir);
        identify_probing(peer_pid, self.self_pid, &running, parent, is_runtime) == Caller::SelfAgent
    }

    #[cfg(test)]
    fn peer_agent_with(
        &self,
        peer_pid: Option<u32>,
        parent: impl Fn(u32) -> Option<u32>,
    ) -> Option<String> {
        self.peer_agent_probing(peer_pid, parent, |_| Some(false))
    }

    #[cfg(test)]
    fn is_self_with(&self, peer_pid: Option<u32>, parent: impl Fn(u32) -> Option<u32>) -> bool {
        self.is_self_probing(peer_pid, parent, |_| Some(false))
    }
}

#[cfg(test)]
#[path = "communication_policy_tests.rs"]
mod tests;
