//! Which turn tracks a live process is still working in (#2639).
//!
//! The reclaimer's ownership and age checks read files git and the runtime
//! write; neither proves nobody is inside the track right now. A shell, a
//! build, or a sub-agent whose working directory is a track would be left
//! standing in a deleted directory. Before reclaiming, ask the OS for every
//! visible process's current directory and keep any track one of them sits
//! in. The edges below say which processes are judged without one, the
//! macOS `login` exception among them.
//!
//! Only the working directory is checked, not open files: it is one cheap
//! query per process, and it is what a process "in" a track has.
//!
//! The guarantee is best-effort, and its edges are explicit:
//! - A process the OS refuses to describe to us is classified by whose it
//!   is. One that shares none of its uids with us is skipped: it cannot be
//!   a process we started. One that shares any, or whose owner cannot be
//!   read, makes the scan *incomplete*: a child of ours can make itself
//!   opaque (Linux `prctl(PR_SET_DUMPABLE, 0)`, an exec of a setuid
//!   helper) without leaving the track, so a refusal proves nothing about
//!   where it is.
//! - "Shares any uid" compares every uid of the process (real, effective,
//!   saved, and on Linux filesystem) with every uid of ours, on every
//!   platform. It is deliberately wide. A setuid helper a child of ours
//!   exec'd inside a track keeps our real uid and the track as its working
//!   directory, but not our effective uid; a setuid `login` that never
//!   entered a track looks exactly the same, and no uid tells them apart.
//!   Both are kept, so while such a program of ours runs nothing is
//!   reclaimed. Skipping them would delete the helper's directory under it.
//!   The one exception, a `login` past authentication, is the next-but-one
//!   item.
//! - macOS splits the refusal further, because a sandboxed scanner (the
//!   runtime's own sweep runs in one) is refused for reasons no uid check
//!   gives. A process that shares a uid with us and answers
//!   `PROC_PIDTASKINFO` (which passes the same uid check) but not its
//!   working directory was refused by a policy on that directory, which
//!   then is one we cannot read, so not inside a track we could delete; it
//!   is skipped too. One edge remains, and it is narrow: a track entered
//!   through a firmlink or symlink path the policy denies.
//! - One refusing program of ours is skipped, on macOS only: the setuid
//!   `/usr/bin/login` a terminal tab runs (#2723). This is a deliberate
//!   exception to "never remove a track a live process is in": the
//!   wrapper's *own* working directory is not checked, and cannot be, since
//!   it refuses. If it was started inside a track, the track can be
//!   reclaimed under it. That is accepted because after it starts the
//!   session it only waits for its child and closes the session; it does
//!   no work in its directory and never reads it again. The child, the
//!   shell that does work, runs as us and keeps its track on its own.
//!   Every check below fails closed, leaving the process opaque:
//!   - the kernel's path of the running executable is exactly one in
//!     [`SESSION_WRAPPERS`](imp::SESSION_WRAPPERS), and that file is
//!     root-owned, setuid and SIP-restricted, so no user or agent put it
//!     there;
//!   - some child of it, at the moment that child was probed, gave a
//!     verdict of its own (a working directory, or a policy hiding one),
//!     so it is past authentication rather than prompting. The check does
//!     not know that child is the shell, nor that it is still alive when
//!     the wrapper is judged; it proves only that a process the wrapper
//!     started was inspected on its own. A child that refused, exited or
//!     could not be read does not count;
//!   - parent and child are matched by the kernel's boot-unique process id
//!     (`PROC_PIDUNIQIDENTIFIERINFO`; 0 is refused), never by pid, and the
//!     wrapper's id is read again after the executable lookup.
//! - Every process's id is read before and after its probe, on macOS. If
//!   the two differ, the pid changed hands mid-probe and the verdict may be
//!   about the newcomer (its owner, its task info), so it is thrown away
//!   and the pid observed again, a few times, before the probe is called
//!   failed. If nothing holds the pid afterwards, the process exited and
//!   is gone. If an id read fails otherwise, any verdict but a block
//!   becomes a failure, a working directory included: it keeps one track,
//!   not an unseen newcomer's. No verdict about two processes is ever
//!   used to skip one.
//!
//!   `sudo` and `su` are deliberately not on the list: their child runs as
//!   root, is skipped as foreign, and the setuid parent is the only thing
//!   left that keeps the track it works in.
//! - Any other failure to inspect (an unreadable `/proc`, an error while
//!   listing it, an unexpected error) also makes the scan incomplete.
//! - An incomplete scan shields every track: when we cannot tell, we keep.
//!   The price is that one opaque process of ours (a nondumpable build, a
//!   setuid helper) stops all reclamation until it exits. Telling it apart
//!   from an occupant needs the creator of the track to take part, which
//!   this check does not have.
//! - The owner comes from a query the OS answers when the working
//!   directory one refuses: `/proc/<pid>/status` on Linux,
//!   `PROC_PIDT_SHORTBSDINFO` on macOS. The refusal itself is never taken
//!   as proof of a stranger: on macOS a sandbox policy can refuse our own
//!   processes too.
//! - A process can still enter a track between the scan and the removal.
//!   [`super::reclaim::reclaim`] rescans right before it deletes, which
//!   narrows that window to a few syscalls; it cannot close it, for the same
//!   reason.
//! - On a platform with no implementation the scan is complete and empty, so
//!   the reclaimer behaves as it did before this check existed.

use std::path::{Path, PathBuf};

/// What the OS told us about running processes.
pub(super) struct Scan {
    /// Working directories of every process we could inspect, excluding our
    /// own (a sweep run from inside a track must not keep it alive on its
    /// own account — it is about to leave).
    pub(super) cwds: Vec<PathBuf>,
    /// False when some process we should have been able to inspect could
    /// not be read. Such a scan proves nothing about any track.
    pub(super) complete: bool,
    /// The processes that refused inspection and may be ours (they run as
    /// us, or their owner could not be read), filled only when the
    /// scan is incomplete, so a caller can say *why* it kept everything
    /// instead of reporting nothing to do (#2723).
    pub(super) opaque: Vec<OpaqueProcess>,
    /// True when the process list, or some process in it, could not be
    /// read at all — a cause of incompleteness no pid in `opaque` covers,
    /// so it must be reported alongside them, not instead of them.
    pub(super) failed: bool,
    /// Set by [`excuse`]: a process the user vouched for has exited or its
    /// pid now names another process, so the vouch no longer holds.
    pub(super) vouch_lost: Option<u32>,
}

/// A process that would not tell us its working directory and may be ours:
/// it runs as us, or its owner could not be read either. It might be inside
/// any track.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct OpaqueProcess {
    pub pid: u32,
    /// Its short command name, when the OS gives even that.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Which process this is, as an opaque token: a hash of the boot and
    /// an id the OS never reuses within one (the unique process id on
    /// macOS, the pidfs inode on Linux). `None` when the OS would not say,
    /// or the id changed across the probe; such a process can never be
    /// vouched for. The blocked report prints it next to the pid, and an
    /// `--ignore-opaque <pid>:<token>` vouch binds to it, so a later
    /// process that takes the pid over is never excused in its place
    /// (review on #2727).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

/// Hex digits of the hash kept in a token: 64 bits, so two processes at
/// one pid collide with odds of 2^-64.
const TOKEN_HEX_LEN: usize = 16;

/// The token naming process `id` (unique within `boot`) on boot `boot`.
pub(super) fn token(boot: &str, id: u64) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(boot.as_bytes());
    h.update([0]);
    h.update(id.to_le_bytes());
    let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    hex[..TOKEN_HEX_LEN].to_owned()
}

impl OpaqueProcess {
    /// The process at `pid` that refused inspection, whose never-reused
    /// `id` is known (`None` when it is not), on boot `boot`. Without
    /// both there is no token, and it can never be vouched for.
    pub fn identified(pid: u32, name: Option<String>, id: Option<u64>, boot: Option<&str>) -> Self {
        let token = id.zip(boot).map(|(id, boot)| token(boot, id));
        Self { pid, name, token }
    }

    /// The process at `pid` that refused inspection, with its id read
    /// `before` and `after` that inspection. They must agree: if the pid
    /// exited and was reused in between, the refusal belongs to one
    /// process and the later id to another, so the identity is dropped
    /// rather than pinned to the newcomer (re-review on #2727).
    pub fn observed(
        pid: u32,
        name: Option<String>,
        before: Option<u64>,
        after: Option<u64>,
        boot: Option<&str>,
    ) -> Self {
        Self::identified(pid, name, before.filter(|_| before == after), boot)
    }
}

/// What inspecting one process (or one entry of the process list) gave.
#[derive(Clone, Debug, PartialEq)]
// Some platforms list no processes at all; the classification is shared
// regardless.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub(super) enum Probe {
    /// Its working directory.
    Cwd(PathBuf),
    /// Exited before we could look.
    Gone,
    /// Refused, and it runs as another user.
    Foreign,
    /// Refused, runs as us, but its other details are readable: a policy
    /// hid its directory, which then is not one we could delete.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Hidden,
    /// Refused, runs as us, but is a session wrapper some child of which
    /// was inspected on its own (macOS `login`, #2723). Its own directory
    /// is not known; see the module docs for why that is accepted.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Wrapper,
    /// Refused, and it runs as us — or we could not tell whose it is.
    Opaque,
    /// The process list or the process could not be read.
    Failed,
}

pub(super) fn scan() -> Scan {
    if let Some(pretend) = testing::blinded_by() {
        let Some((opaque, failed)) = pretend else {
            return classify([], false);
        };
        return Scan {
            cwds: Vec::new(),
            complete: false,
            opaque,
            failed,
            vouch_lost: None,
        };
    }
    let mut opaque = Vec::new();
    let probes = imp::probes(std::process::id(), &mut opaque);
    let mut scan = classify(probes, testing::lenient());
    if !scan.complete {
        scan.opaque = opaque;
    }
    scan
}

/// [`scan`], then [`excuse`] the `vouched` processes.
pub(super) fn scan_excusing(vouched: &[OpaqueProcess]) -> Scan {
    let mut scan = scan();
    excuse(&mut scan, vouched);
    scan
}

/// Drop the opaque processes the user vouched for (`--ignore-opaque`,
/// #2723). A vouch names one process — pid *and* token — so it holds
/// only while that very process still refuses inspection: if it exited,
/// or its pid now belongs to another process, the scan stays incomplete
/// and `vouch_lost` says which (review on #2727). Otherwise only those
/// processes stop counting, and the scan turns complete again only when
/// none is left and nothing failed to read — a read failure is never
/// something a pid can excuse.
pub(super) fn excuse(scan: &mut Scan, vouched: &[OpaqueProcess]) {
    if vouched.is_empty() {
        return;
    }
    let same = |v: &OpaqueProcess, p: &OpaqueProcess| {
        p.pid == v.pid && v.token.is_some() && p.token == v.token
    };
    if let Some(lost) = vouched
        .iter()
        .find(|v| !scan.opaque.iter().any(|p| same(v, p)))
    {
        scan.complete = false;
        scan.vouch_lost = Some(lost.pid);
        return;
    }
    scan.opaque.retain(|p| !vouched.iter().any(|v| same(v, p)));
    if scan.opaque.is_empty() && !scan.failed {
        scan.complete = true;
    }
}

/// Fold probes into a [`Scan`]. `lenient` skips [`Probe::Opaque`] instead
/// of failing the scan on it; only tests set it, through
/// [`testing::ignore_opaque_processes`].
pub(super) fn classify(probes: impl IntoIterator<Item = Probe>, lenient: bool) -> Scan {
    let mut out = Scan {
        cwds: Vec::new(),
        complete: true,
        opaque: Vec::new(),
        vouch_lost: None,
        failed: false,
    };
    for p in probes {
        match p {
            Probe::Cwd(c) => out.cwds.push(c),
            Probe::Gone | Probe::Foreign | Probe::Hidden | Probe::Wrapper => {}
            Probe::Opaque if lenient => {}
            Probe::Opaque => out.complete = false,
            Probe::Failed => {
                out.complete = false;
                out.failed = true;
            }
        }
    }
    out
}

/// Probe every pid in a `/proc`-style listing except `me`. An entry the
/// listing failed to yield is a [`Probe::Failed`], never silently dropped.
#[cfg(any(test, target_os = "linux"))]
pub(super) fn probe_all(
    names: impl IntoIterator<Item = std::io::Result<std::ffi::OsString>>,
    me: u32,
    mut probe: impl FnMut(u32) -> Probe,
) -> Vec<Probe> {
    names
        .into_iter()
        .filter_map(|n| match n {
            Err(_) => Some(Probe::Failed),
            Ok(n) => n
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|&pid| pid != me)
                .map(&mut probe),
        })
        .collect()
}

/// Reading a `/proc/<pid>/status` text, apart from the file reads so tests
/// can drive every branch with any text.
#[cfg(any(test, target_os = "linux"))]
pub(super) mod status {
    use super::Probe;
    use std::io::{self, ErrorKind};

    /// How many uids the kernel prints on the `Uid:` line.
    pub(super) const UID_SLOTS: usize = 4;

    /// The uids on its `Uid:` line: real, effective, saved and filesystem.
    /// `None` when the line is missing, holds a non-number, or holds other
    /// than exactly four uids: a missing slot might be ours, so a partial
    /// line is no answer.
    pub(in super::super) fn uids(status: &str) -> Option<[u32; UID_SLOTS]> {
        let line = status.lines().find_map(|l| l.strip_prefix("Uid:"))?;
        let ids: Vec<u32> = line
            .split_whitespace()
            .map(|n| n.parse().ok())
            .collect::<Option<_>>()?;
        ids.try_into().ok()
    }

    /// The command name on its `Name:` line: the same name `comm` holds.
    pub(in super::super) fn name(status: &str) -> Option<String> {
        let name = status.lines().find_map(|l| l.strip_prefix("Name:"))?.trim();
        Some(name.to_owned()).filter(|n| !n.is_empty())
    }

    /// Classify a process whose working directory refused us, from the
    /// result of reading its `status`; `mine` are our own uids. See the
    /// module docs for the rule.
    pub(in super::super) fn judge(status: io::Result<String>, mine: &[u32]) -> Probe {
        match status {
            Err(e) if e.kind() == ErrorKind::NotFound => Probe::Gone,
            Err(_) => Probe::Opaque,
            Ok(text) => match uids(&text) {
                Some(ids) if !ids.iter().any(|id| mine.contains(id)) => Probe::Foreign,
                _ => Probe::Opaque,
            },
        }
    }
}

/// Must `track` be kept? Yes when the scan is incomplete, or when `track`
/// (or any directory below it) is some process's working directory. `track`
/// is canonicalized first because the OS reports resolved paths.
pub(super) fn shields(track: &Path, scan: &Scan) -> bool {
    if !scan.complete {
        return true;
    }
    let track = super::canonicalize(track).unwrap_or_else(|_| track.to_path_buf());
    scan.cwds.iter().any(|c| c.starts_with(&track))
}

/// Test-only control of the scan, for this crate's tests and (behind the
/// `test-support` feature) for crates that drive the reclaimer in theirs.
#[cfg(any(test, feature = "test-support"))]
pub mod testing {
    use super::OpaqueProcess;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    /// One pretended scan: blind, blaming these processes (and a read
    /// failure when the flag is set), or `None` for a complete, empty one.
    pub type PretendScan = Option<(Vec<OpaqueProcess>, bool)>;

    thread_local! {
        static LENIENT: Cell<bool> = const { Cell::new(false) };
        static BLINDED_BY: RefCell<VecDeque<PretendScan>> = const { RefCell::new(VecDeque::new()) };
    }

    /// From now on, on this thread, every scan comes back incomplete and
    /// blames `procs` — and, when `failed`, an unreadable process list or
    /// process too — whatever actually runs: the only way to drive the
    /// "kept because the scan was blind" report on a machine that has no
    /// opaque process of ours.
    pub fn pretend_scan_blind(procs: Vec<OpaqueProcess>, failed: bool) {
        pretend_scans(vec![Some((procs, failed))]);
    }

    /// From now on, on this thread, successive scans come back as `scans`
    /// in order, the last one repeating: how a test makes the world change
    /// between the survey and the rescan right before a delete.
    pub fn pretend_scans(scans: Vec<PretendScan>) {
        BLINDED_BY.with(|b| *b.borrow_mut() = scans.into());
    }

    /// `None` when no scan is pretended; otherwise the next pretended one.
    pub(super) fn blinded_by() -> Option<PretendScan> {
        BLINDED_BY.with(|b| {
            let mut b = b.borrow_mut();
            if b.len() > 1 {
                b.pop_front()
            } else {
                b.front().cloned()
            }
        })
    }

    /// From now on, on this thread, a process that refuses inspection and
    /// runs as us is assumed not to be inside any track. A test's tracks
    /// live in its own temp dir, where no process it did not start can be;
    /// without this, one opaque process on the test machine (CI runners
    /// have them) would keep every track and fail every reclaim test.
    /// Processes that *can* be inspected are still seen, so occupancy
    /// tests keep working.
    pub fn ignore_opaque_processes() {
        LENIENT.with(|l| l.set(true));
    }

    pub(super) fn lenient() -> bool {
        LENIENT.with(Cell::get)
    }
}

#[cfg(not(any(test, feature = "test-support")))]
mod testing {
    pub(super) fn lenient() -> bool {
        false
    }

    pub(super) fn blinded_by() -> Option<Option<(Vec<super::OpaqueProcess>, bool)>> {
        None
    }
}

#[cfg(target_os = "linux")]
pub(super) mod imp {
    use super::{OpaqueProcess, Probe};
    use std::io::{self, ErrorKind};

    /// Probe every process but `me`; the ones that come back
    /// [`Probe::Opaque`] are also pushed onto `opaque`.
    pub(super) fn probes(me: u32, opaque: &mut Vec<OpaqueProcess>) -> Vec<Probe> {
        let (Ok(entries), Ok(mine)) = (std::fs::read_dir("/proc"), uids("self")) else {
            return vec![Probe::Failed];
        };
        let boot = boot_id();
        super::probe_all(entries.map(|e| e.map(|e| e.file_name())), me, |pid| {
            let before = identity(pid);
            let (p, name) = inspect(pid, &mine);
            if p == Probe::Opaque {
                let after = identity(pid);
                opaque.push(OpaqueProcess::observed(
                    pid,
                    name,
                    before,
                    after,
                    boot.as_deref(),
                ));
            }
            p
        })
    }

    /// Inspect `pid`; `mine` are our own uids. The command name is set
    /// only when `pid` refused its directory, and comes from the very
    /// `status` read that judged it, so a pid reused after the scan cannot
    /// lend the report another process's name.
    pub(in super::super) fn inspect(pid: u32, mine: &[u32]) -> (Probe, Option<String>) {
        match std::fs::read_link(format!("/proc/{pid}/cwd")) {
            Ok(c) => (Probe::Cwd(c), None),
            Err(e) if e.kind() == ErrorKind::NotFound => (Probe::Gone, None),
            // The owner comes from `status`, which stays readable when
            // `cwd` does not. Not from the `/proc/<pid>` inode: for a
            // nondumpable process that reports root, which would pass our
            // own child off as another user's.
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                let status = std::fs::read_to_string(format!("/proc/{pid}/status"));
                let name = status.as_deref().ok().and_then(super::status::name);
                (super::status::judge(status, mine), name)
            }
            Err(_) => (Probe::Failed, None),
        }
    }

    /// This boot's id, which `/proc` keeps readable to everyone.
    fn boot_id() -> Option<String> {
        let id = std::fs::read_to_string(BOOT_ID).ok()?;
        Some(id.trim().to_owned()).filter(|i| !i.is_empty())
    }

    /// `pid`'s never-reused id: the inode of a pidfd for it, which pidfs
    /// (Linux 6.9+) numbers uniquely per process for the whole boot.
    /// `None` on an older kernel, where every pidfd shares one anonymous
    /// inode, so no vouch is possible there; and on a 32-bit `ino_t`,
    /// which pidfs cannot keep unique. `pidfd_open` needs no access to
    /// the process, so it answers for one that refuses `cwd`.
    // `f_type` and `ino_t` are 64-bit on some targets and narrower on
    // others, so the widening `from`s are no-ops only on some.
    #[allow(clippy::useless_conversion)]
    pub(in super::super) fn identity(pid: u32) -> Option<u64> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        if size_of::<libc::ino_t>() < size_of::<u64>() {
            return None;
        }
        let pid = libc::pid_t::try_from(pid).ok()?;
        // SAFETY: pidfd_open takes a pid and flags and returns a new fd.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        let fd = libc::c_int::try_from(fd).ok().filter(|fd| *fd >= 0)?;
        // SAFETY: a fresh fd we own.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: plain-integer structs; all-zero is valid, and each is
        // filled by the call on the fd we own.
        let (mut fs, mut st): (libc::statfs, libc::stat) = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatfs(fd.as_raw_fd(), &mut fs) } != 0
            || i64::from(fs.f_type) != PIDFS_MAGIC
            || unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0
        {
            return None;
        }
        Some(u64::from(st.st_ino))
    }

    /// Where Linux keeps this boot's random id.
    const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";

    /// `PID_FS_MAGIC` from `<linux/magic.h>`: the pidfs filesystem.
    const PIDFS_MAGIC: i64 = 0x5049_4446;

    /// Real, effective, saved and filesystem uids of `/proc/<pid>`.
    pub(in super::super) fn uids(pid: &str) -> io::Result<[u32; super::status::UID_SLOTS]> {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
        super::status::uids(&status).ok_or_else(|| io::Error::from(ErrorKind::InvalidData))
    }
}

#[cfg(target_os = "macos")]
#[path = "occupied/macos.rs"]
pub(super) mod imp;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::{OpaqueProcess, Probe};

    pub(super) fn probes(_me: u32, _opaque: &mut Vec<OpaqueProcess>) -> Vec<Probe> {
        Vec::new()
    }
}
