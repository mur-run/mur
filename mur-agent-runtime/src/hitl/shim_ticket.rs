//! One-time shim tickets: how a CLI-spawn turn's MCP shim proves it is the
//! shim this turn spawned.
//!
//! Since #2747 that proof no longer releases anything: whatever answers on
//! the shim's connection is an MCP client, which no person may be watching,
//! so a trusted shim may deny its own turn's approvals but never allow them
//! (see `hitl::authority`). The shim no longer elicits at all — prompts stay
//! with the spawning turn's client — but trust still decides which refusal
//! an allow gets and that a deny is recorded under the `mcp` surface.
//!
//! The shim cannot read `secrets/approval.token` — it runs under the CLI,
//! which runs under the sealed agent. The processes we must refuse (the
//! agent's own `bash` children) share its uid and can dial the same socket,
//! so "same user" proves nothing. What the shim can prove is narrower: that
//! it is the one this turn spawned. Two checks, both required:
//!
//! 1. **Ticket.** `cli_spawn` issues 32 random bytes per turn and hands them
//!    to the shim through the MCP config's `env`. The first `shim/hello` that
//!    presents it (constant-time compare) redeems it; it cannot be redeemed
//!    twice.
//! 2. **Lineage.** The redeeming connection's peer pid must be a strict
//!    descendant of the CLI process this turn spawned. The config file is
//!    readable by `bash`, so a leftover background job could hold the ticket;
//!    it cannot hold the ancestry — its parent is the runtime, not the CLI.
//!    A correct ticket from the wrong lineage is treated as stolen and burned.
//!
//! Trust is scoped to one connection and one task: a trusted connection may
//! allow only approvals the gate raised for that task, and everything is
//! revoked when the turn ends. The CLI's own children (user-installed hooks
//! for the `claude` backend, which uses the user's `~/.claude`) pass the
//! lineage check; they are the user's own software, inside the trust
//! boundary by construction.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use subtle::ConstantTimeEq;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

/// The env var the shim reads its ticket from. Shared with `mcp_config_json`
/// through `mur_common::cli_backend`, so the writer and reader cannot drift.
pub use mur_common::cli_backend::SHIM_TICKET_ENV;

/// Random bytes per ticket. 256 bits: not guessable over a local socket.
const TICKET_BYTES: usize = 32;

/// How far up the process tree lineage is walked before giving up. A real
/// shim is two or three levels under the CLI; the cap only bounds a cycle
/// from a pid being reused mid-walk.
pub(crate) const MAX_LINEAGE_DEPTH: usize = 64;

/// `HelloRefusal::NotReady`'s wire message; the shim retries on exactly this.
pub const NOT_READY: &str = "shim ticket not ready yet; retry";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelloRefusal {
    /// No live ticket for this task (never issued, already redeemed, or the
    /// turn ended).
    Unknown,
    /// Issued, but the CLI's pid is not bound yet. Not consumed; retry.
    NotReady,
    /// The ticket did not match. Not consumed: 256 bits cannot be guessed,
    /// and burning on a miss would let any process deny the real shim.
    BadTicket,
    /// Right ticket, wrong process tree. Burned: the ticket leaked.
    NotDescendant,
    /// The transport could not say who is on the other end.
    NoPeer,
}

impl HelloRefusal {
    pub fn message(self) -> &'static str {
        match self {
            Self::Unknown => "no shim ticket is live for this task",
            Self::NotReady => NOT_READY,
            Self::BadTicket => "shim ticket did not match",
            Self::NotDescendant => {
                "the connecting process is not a child of this turn's CLI; ticket revoked"
            }
            Self::NoPeer => "cannot identify the connecting process on this platform",
        }
    }
}

/// The `tools/call`s a CLI-spawn turn's shim has in flight. They arrive on the
/// agent's socket, outside the turn's own future, so dropping that future does
/// not stop them; this does.
#[derive(Debug, Clone, Default)]
pub struct TurnCalls {
    over: CancellationToken,
    running: TaskTracker,
}

impl TurnCalls {
    /// Run `call` until the turn ends; `None` if it ended first. A call that
    /// arrives after the end is never polled.
    pub async fn run<F: Future>(&self, call: F) -> Option<F::Output> {
        self.running
            .track_future(self.over.run_until_cancelled(call))
            .await
    }

    /// End the turn's calls and wait until each one's future is dropped. Work
    /// a tool already handed to a blocking thread (the `rm` move to the trash)
    /// still runs to its end.
    pub async fn stop(&self) {
        self.over.cancel();
        self.running.close();
        self.running.wait().await;
    }
}

/// Per-connection identity, created by the transport and carried in
/// `RequestContext`. Dies with the connection, so trust cannot outlive it.
#[derive(Debug, Default)]
pub struct Connection {
    peer_pid: Option<u32>,
    shim_task: OnceLock<(String, TurnCalls)>,
}

impl Connection {
    pub fn new(peer_pid: Option<u32>) -> Self {
        Self {
            peer_pid: peer_pid.filter(|p| *p != 0),
            shim_task: OnceLock::new(),
        }
    }
}

struct Entry {
    generation: u64,
    /// `None` once redeemed.
    ticket: Option<String>,
    cli_pid: Option<u32>,
    calls: TurnCalls,
}

#[derive(Default)]
struct State {
    next_generation: u64,
    live: HashMap<String, Entry>,
    /// hitl_id → task_id, for every approval the gate is waiting on.
    owners: HashMap<String, String>,
}

/// Shared between the task runner (issue / bind / revoke), the gate (records
/// which task raised each approval) and the dispatcher (`shim/hello`,
/// `tool/hitl_respond`). Cheap to clone.
#[derive(Clone, Default)]
pub struct ShimTrust {
    inner: Arc<Mutex<State>>,
}

/// Revokes one turn's ticket and trust when dropped — on success, error or
/// cancellation alike.
pub struct Issued {
    trust: ShimTrust,
    task_id: String,
    generation: u64,
    calls: TurnCalls,
    pub ticket: String,
}

impl Issued {
    /// Record the CLI's pid once it exists. Until then `redeem` answers
    /// `NotReady`.
    pub fn bind_cli_pid(&self, pid: u32) {
        let mut s = self.trust.lock();
        if let Some(e) = s.live.get_mut(&self.task_id)
            && e.generation == self.generation
        {
            e.cli_pid = Some(pid);
        }
    }
}

impl Drop for Issued {
    fn drop(&mut self) {
        self.calls.over.cancel();
        let mut s = self.trust.lock();
        // Only our own generation: a newer turn on the same task id keeps its
        // ticket.
        if s.live
            .get(&self.task_id)
            .is_some_and(|e| e.generation == self.generation)
        {
            s.live.remove(&self.task_id);
            let task = self.task_id.clone();
            s.owners.retain(|_, t| *t != task);
        }
    }
}

impl ShimTrust {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // A poisoned lock means a panic mid-update; the maps are still
        // consistent enough to deny from, and denying is the safe direction.
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn issue(&self, task_id: &str) -> Issued {
        self.issue_for(task_id, TurnCalls::default())
    }

    /// [`Self::issue`], with the calls handle the caller will `stop`.
    pub fn issue_for(&self, task_id: &str, calls: TurnCalls) -> Issued {
        let ticket = generate();
        let mut s = self.lock();
        s.next_generation += 1;
        let generation = s.next_generation;
        s.live.insert(
            task_id.to_string(),
            Entry {
                generation,
                ticket: Some(ticket.clone()),
                cli_pid: None,
                calls: calls.clone(),
            },
        );
        Issued {
            trust: self.clone(),
            task_id: task_id.to_string(),
            generation,
            calls,
            ticket,
        }
    }

    /// The calls of the turn a `tools/call` belongs to. A redeemed connection
    /// stays with the turn it redeemed for, even once a later turn reuses the
    /// id. `None` when no live CLI-spawn turn is behind the call, which includes
    /// a connection that never redeemed and calls after its turn ended.
    pub fn calls_of(&self, conn: Option<&Connection>, task_id: &str) -> Option<TurnCalls> {
        if let Some((_, calls)) = conn.and_then(|c| c.shim_task.get()) {
            return Some(calls.clone());
        }
        self.lock().live.get(task_id).map(|e| e.calls.clone())
    }

    /// Redeem with the platform's real process tree.
    pub fn redeem(
        &self,
        conn: &Connection,
        task_id: &str,
        ticket: &str,
    ) -> Result<(), HelloRefusal> {
        self.redeem_with(conn, task_id, ticket, parent_of)
    }

    fn redeem_with(
        &self,
        conn: &Connection,
        task_id: &str,
        ticket: &str,
        parent: impl Fn(u32) -> Option<u32>,
    ) -> Result<(), HelloRefusal> {
        let peer = conn.peer_pid.ok_or(HelloRefusal::NoPeer)?;
        let mut s = self.lock();
        let e = s.live.get_mut(task_id).ok_or(HelloRefusal::Unknown)?;
        let expected = e.ticket.as_deref().ok_or(HelloRefusal::Unknown)?;
        if !bool::from(expected.as_bytes().ct_eq(ticket.as_bytes())) {
            return Err(HelloRefusal::BadTicket);
        }
        let cli = e.cli_pid.ok_or(HelloRefusal::NotReady)?;
        e.ticket = None;
        if !is_strict_descendant(peer, cli, parent) {
            // Burned above and not restored: the ticket leaked, so the real
            // shim loses it too and this turn's approvals fail closed.
            return Err(HelloRefusal::NotDescendant);
        }
        conn.shim_task
            .set((task_id.to_string(), e.calls.clone()))
            .map_err(|_| HelloRefusal::Unknown)?;
        Ok(())
    }

    pub fn record_owner(&self, hitl_id: &str, task_id: &str) {
        self.lock()
            .owners
            .insert(hitl_id.to_string(), task_id.to_string());
    }

    pub fn forget_owner(&self, hitl_id: &str) {
        self.lock().owners.remove(hitl_id);
    }

    /// True when `conn` is the redeemed shim of the live turn that raised
    /// `hitl_id`.
    pub fn authorizes(&self, conn: Option<&Connection>, hitl_id: &str) -> bool {
        let Some((task, _)) = conn.and_then(|c| c.shim_task.get()) else {
            return false;
        };
        let s = self.lock();
        s.owners.get(hitl_id) == Some(task) && s.live.get(task).is_some_and(|e| e.ticket.is_none())
    }
}

fn generate() -> String {
    use rand::RngCore as _;
    let mut bytes = [0u8; TICKET_BYTES];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn is_strict_descendant(pid: u32, ancestor: u32, parent: impl Fn(u32) -> Option<u32>) -> bool {
    let mut cur = pid;
    for _ in 0..MAX_LINEAGE_DEPTH {
        match parent(cur) {
            Some(p) if p == ancestor => return true,
            Some(p) if p > 1 && p != cur => cur = p,
            _ => return false,
        }
    }
    false
}

/// `PROC_PIDT_SHORTBSDINFO` from `<sys/proc_info.h>`. Not in the `libc`
/// release this workspace locks, so declared here (as `mur-track` does).
/// Unlike `PROC_PIDTBSDINFO`, which is EPERM for another user's process, the
/// kernel answers it for any pid: a terminal launched through root's
/// `/usr/bin/login` (Ghostty, Terminal.app) puts a root process in the
/// owner's own lineage, and the full flavor broke the walk there.
#[cfg(target_os = "macos")]
const PROC_PIDT_SHORTBSDINFO: libc::c_int = 13;

/// `struct proc_bsdshortinfo` from `<sys/proc_info.h>`.
#[cfg(target_os = "macos")]
#[repr(C)]
struct ProcBsdShortInfo {
    pid: u32,
    ppid: u32,
    pgid: u32,
    status: u32,
    comm: [libc::c_char; 16],
    flags: u32,
    uid: libc::uid_t,
    gid: libc::gid_t,
    ruid: libc::uid_t,
    rgid: libc::gid_t,
    svuid: libc::uid_t,
    svgid: libc::gid_t,
    rfu: u32,
}

#[cfg(target_os = "macos")]
const _: () = assert!(std::mem::size_of::<ProcBsdShortInfo>() == 64);

#[cfg(target_os = "macos")]
pub(crate) fn parent_of(pid: u32) -> Option<u32> {
    // SAFETY: the struct is plain integers; all-zero is a valid value.
    let mut info: ProcBsdShortInfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<ProcBsdShortInfo>() as libc::c_int;
    // SAFETY: `info` is `size` writable bytes laid out as the flavor's struct.
    let rc = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            PROC_PIDT_SHORTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    (rc == size).then_some(info.ppid)
}

#[cfg(target_os = "linux")]
pub(crate) fn parent_of(pid: u32) -> Option<u32> {
    // Direct read works before the seal and for `/proc/self`; after the seal
    // every other pid is EACCES, so ask the pre-seal oracle (#2435 follow-up).
    use crate::sandbox::ppid_oracle;
    ppid_oracle::read_ppid(pid).or_else(|| ppid_oracle::installed()?.parent_of(pid))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn parent_of(_pid: u32) -> Option<u32> {
    // No lineage, no trust: the shim path fails closed here.
    None
}

/// Whether `pid` is running as an agent runtime, by the kernel's name for it.
///
/// The check the lock files cannot give: `running.lock` is writable by the
/// agent that owns it, so a peer can make its own pid vanish from the
/// pid → agent map. It cannot rename its process. `None` when the name
/// cannot be read — a gone process, a lookup the sandbox refused, or a
/// platform with no probe — which callers must not read as "not a runtime".
#[cfg(target_os = "macos")]
pub(crate) fn is_agent_runtime(pid: u32) -> Option<bool> {
    // SAFETY: the struct is plain integers; all-zero is a valid value.
    let mut info: ProcBsdShortInfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<ProcBsdShortInfo>() as libc::c_int;
    // SAFETY: `info` is `size` writable bytes laid out as the flavor's struct.
    let rc = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            PROC_PIDT_SHORTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if rc != size {
        return None;
    }
    let comm: Vec<u8> = info
        .comm
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as u8)
        .collect();
    Some(crate::communication_policy::is_runtime_comm(
        &String::from_utf8_lossy(&comm),
    ))
}

#[cfg(target_os = "linux")]
pub(crate) fn is_agent_runtime(pid: u32) -> Option<bool> {
    // Same split as `parent_of`: direct before the seal, the pre-seal oracle
    // after it.
    use crate::sandbox::ppid_oracle;
    ppid_oracle::read_comm(pid)
        .or_else(|| ppid_oracle::installed()?.comm_of(pid))
        .map(|c| crate::communication_policy::is_runtime_comm(&c))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn is_agent_runtime(_pid: u32) -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLI: u32 = 500;
    const RUNTIME: u32 = 100;

    /// runtime(100) → cli(500) → node(510) → shim(520); runtime → bash(600).
    fn tree(pid: u32) -> Option<u32> {
        match pid {
            520 => Some(510),
            510 => Some(CLI),
            CLI => Some(RUNTIME),
            600 => Some(RUNTIME),
            RUNTIME => Some(1),
            _ => None,
        }
    }

    fn ready(trust: &ShimTrust, task: &str) -> Issued {
        let t = trust.issue(task);
        t.bind_cli_pid(CLI);
        t
    }

    #[test]
    fn the_spawned_shim_redeems_once() {
        let trust = ShimTrust::default();
        let t = ready(&trust, "t1");
        let shim = Connection::new(Some(520));
        assert_eq!(trust.redeem_with(&shim, "t1", &t.ticket, tree), Ok(()));
        let again = Connection::new(Some(520));
        assert_eq!(
            trust.redeem_with(&again, "t1", &t.ticket, tree),
            Err(HelloRefusal::Unknown),
            "a ticket is single-use"
        );
    }

    #[test]
    fn a_stolen_ticket_from_bash_is_refused_and_burned() {
        let trust = ShimTrust::default();
        let t = ready(&trust, "t1");
        let bash = Connection::new(Some(600));
        assert_eq!(
            trust.redeem_with(&bash, "t1", &t.ticket, tree),
            Err(HelloRefusal::NotDescendant)
        );
        let shim = Connection::new(Some(520));
        assert_eq!(
            trust.redeem_with(&shim, "t1", &t.ticket, tree),
            Err(HelloRefusal::Unknown),
            "a leaked ticket must not stay redeemable"
        );
    }

    #[test]
    fn the_cli_itself_and_unknown_peers_are_not_descendants() {
        let trust = ShimTrust::default();
        let t = ready(&trust, "t1");
        assert_eq!(
            trust.redeem_with(&Connection::new(None), "t1", &t.ticket, tree),
            Err(HelloRefusal::NoPeer)
        );
        assert_eq!(
            trust.redeem_with(&Connection::new(Some(0)), "t1", &t.ticket, tree),
            Err(HelloRefusal::NoPeer),
            "pid 0 is the transport's 'unknown'"
        );
        assert_eq!(
            trust.redeem_with(&Connection::new(Some(CLI)), "t1", &t.ticket, tree),
            Err(HelloRefusal::NotDescendant)
        );
    }

    #[test]
    fn a_wrong_ticket_does_not_burn_the_real_one() {
        let trust = ShimTrust::default();
        let t = ready(&trust, "t1");
        let shim = Connection::new(Some(520));
        assert_eq!(
            trust.redeem_with(&shim, "t1", "00", tree),
            Err(HelloRefusal::BadTicket)
        );
        assert_eq!(trust.redeem_with(&shim, "t1", &t.ticket, tree), Ok(()));
    }

    #[test]
    fn hello_before_the_pid_is_bound_is_not_consumed() {
        let trust = ShimTrust::default();
        let t = trust.issue("t1");
        let shim = Connection::new(Some(520));
        assert_eq!(
            trust.redeem_with(&shim, "t1", &t.ticket, tree),
            Err(HelloRefusal::NotReady)
        );
        t.bind_cli_pid(CLI);
        assert_eq!(trust.redeem_with(&shim, "t1", &t.ticket, tree), Ok(()));
    }

    #[test]
    fn trust_covers_only_its_own_task_and_ends_with_the_turn() {
        let trust = ShimTrust::default();
        let t1 = ready(&trust, "t1");
        let _t2 = ready(&trust, "t2");
        let shim = Connection::new(Some(520));
        trust.redeem_with(&shim, "t1", &t1.ticket, tree).unwrap();
        trust.record_owner("h-own", "t1");
        trust.record_owner("h-other", "t2");

        assert!(trust.authorizes(Some(&shim), "h-own"));
        assert!(!trust.authorizes(Some(&shim), "h-other"), "cross-task");
        assert!(!trust.authorizes(Some(&shim), "h-unknown"));
        assert!(!trust.authorizes(None, "h-own"));
        assert!(
            !trust.authorizes(Some(&Connection::new(Some(520))), "h-own"),
            "trust belongs to the redeeming connection, not the pid"
        );

        drop(t1);
        assert!(
            !trust.authorizes(Some(&shim), "h-own"),
            "revoked at turn end"
        );
    }

    #[test]
    fn an_older_turn_ending_does_not_revoke_a_newer_one() {
        let trust = ShimTrust::default();
        let old = ready(&trust, "t1");
        let new = ready(&trust, "t1");
        drop(old);
        let shim = Connection::new(Some(520));
        assert_eq!(trust.redeem_with(&shim, "t1", &new.ticket, tree), Ok(()));
    }

    #[test]
    fn lineage_walk_is_bounded() {
        // A cycle (pid reuse mid-walk) must terminate, and as "no".
        assert!(!is_strict_descendant(7, 9, |p| Some(if p == 7 {
            8
        } else {
            7
        })));
    }

    /// Another user's process must not break the walk. launchd is
    /// root-owned and always present, so this holds on any Mac without a
    /// real terminal — CI's lineage has no root process to trip over.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_root_owned_process_still_reports_its_parent() {
        assert_eq!(parent_of(1), Some(0));
    }

    /// The probe must answer for a live process, and a test binary is not an
    /// agent runtime — a probe that said yes to everything would turn every
    /// lineage walk into `Unknown`. Probes a spawned `sleep`, not the test
    /// process: this crate's test binary is `mur_agent_runtime-<hash>`, which
    /// the kernel truncates to `mur_agent_runti` — a runtime-shaped name.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_plain_process_is_not_an_agent_runtime() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let is_runtime = is_agent_runtime(child.id());
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(is_runtime, Some(false));
        assert_eq!(is_agent_runtime(u32::MAX - 1), None, "gone pid");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn the_real_process_tree_is_readable() {
        let me = std::process::id();
        let parent = parent_of(me).expect("own parent");
        assert!(is_strict_descendant(me, parent, parent_of));
        assert!(!is_strict_descendant(parent, me, parent_of));
    }
}
