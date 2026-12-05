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
    if let Some((opaque, failed)) = testing::blinded_by() {
        return Scan {
            cwds: Vec::new(),
            complete: false,
            opaque,
            failed,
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

/// Fold probes into a [`Scan`]. `lenient` skips [`Probe::Opaque`] instead
/// of failing the scan on it; only tests set it, through
/// [`testing::ignore_opaque_processes`].
pub(super) fn classify(probes: impl IntoIterator<Item = Probe>, lenient: bool) -> Scan {
    let mut out = Scan {
        cwds: Vec::new(),
        complete: true,
        opaque: Vec::new(),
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

    thread_local! {
        static LENIENT: Cell<bool> = const { Cell::new(false) };
        static BLINDED_BY: RefCell<Option<(Vec<OpaqueProcess>, bool)>> = const { RefCell::new(None) };
    }

    /// From now on, on this thread, every scan comes back incomplete and
    /// blames `procs` — and, when `failed`, an unreadable process list or
    /// process too — whatever actually runs: the only way to drive the
    /// "kept because the scan was blind" report on a machine that has no
    /// opaque process of ours.
    pub fn pretend_scan_blind(procs: Vec<OpaqueProcess>, failed: bool) {
        BLINDED_BY.with(|b| *b.borrow_mut() = Some((procs, failed)));
    }

    pub(super) fn blinded_by() -> Option<(Vec<OpaqueProcess>, bool)> {
        BLINDED_BY.with(|b| b.borrow().clone())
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

    pub(super) fn blinded_by() -> Option<(Vec<super::OpaqueProcess>, bool)> {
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
        super::probe_all(entries.map(|e| e.map(|e| e.file_name())), me, |pid| {
            let (p, name) = inspect(pid, &mine);
            if p == Probe::Opaque {
                opaque.push(OpaqueProcess { pid, name });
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
