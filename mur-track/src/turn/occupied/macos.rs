//! The macOS process scan: `libproc` queries, unique process ids, and the
//! `login` wrapper rule. See the parent module docs for the guarantees.

use super::{OpaqueProcess, Probe};
use std::ffi::CStr;
use std::os::macos::fs::MetadataExt;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Slack added to the pid buffer: processes started between sizing the
/// buffer and filling it.
const PID_SLACK: usize = 64;

/// Probe every process but `me`; the ones that come back
/// [`Probe::Opaque`] are also pushed onto `opaque`.
pub(super) fn probes(me: u32, opaque: &mut Vec<OpaqueProcess>) -> Vec<Probe> {
    let Some(rows) = rows(me) else {
        return vec![Probe::Failed];
    };
    rows.into_iter()
        .map(|r| {
            if r.probe == Probe::Opaque {
                let started = started_of(&r);
                opaque.push(OpaqueProcess {
                    pid: r.pid as u32,
                    name: r.name,
                    started,
                });
            }
            r.probe
        })
        .collect()
}

/// When the process a row was judged on started, for an `--ignore-opaque`
/// vouch to bind to (#2727). Read only for a row whose unique id held
/// across the probe, and kept only if that id still holds after the read:
/// ids are never reused, so the start time is that very process's and not
/// a newcomer's at the pid. `None` otherwise, which is never vouchable.
pub(in super::super) fn started_of(r: &Row) -> Option<u64> {
    let seen = r.ident?;
    let t = started(r.pid)?;
    (ident(r.pid).ok()? == seen).then_some(t)
}

/// One process as the scan saw it.
pub(in super::super) struct Row {
    pub(in super::super) pid: libc::pid_t,
    /// Its boot-unique identity, read before and after the probe;
    /// `None` when either read failed or the two differ, so the probe
    /// may have been of another process.
    pub(in super::super) ident: Option<Ident>,
    pub(in super::super) probe: Probe,
    pub(in super::super) name: Option<String>,
}

/// Probe every process but `me`, then turn the opaque session wrappers
/// into [`Probe::Wrapper`]. `None` when the process list or our own
/// uids could not be read.
pub(in super::super) fn rows(me: u32) -> Option<Vec<Row>> {
    let (Some(pids), Ok(mine)) = (pids(), uids(me as libc::pid_t)) else {
        return None;
    };
    let mut rows: Vec<Row> = pids
        .iter()
        .filter(|&&p| p > 0 && p as u32 != me)
        .map(|&pid| {
            let (ident, probe, name) = observe(|| (ident(pid), cwd_of(pid, &mine), ident(pid)));
            Row {
                pid,
                ident,
                probe,
                name,
            }
        })
        .collect();
    let wrappers: Vec<usize> = (0..rows.len())
        .filter(|&i| rows[i].probe == Probe::Opaque && wraps_session(&rows[i], &rows))
        .collect();
    for i in wrappers {
        rows[i].probe = Probe::Wrapper;
    }
    Some(rows)
}

/// How often [`observe`] looks again at a pid that changed hands
/// mid-probe before it gives up and calls the probe failed.
pub(in super::super) const OBSERVE_ATTEMPTS: usize = 3;

/// Probe one pid with its identity read on both sides (`attempt`
/// returns before, probe, after), so a verdict is only ever one about
/// a single process (review on #2728). The probe stands when the two
/// reads agree. Otherwise:
/// - another process took the pid, or one appeared at an empty pid:
///   look again, up to [`OBSERVE_ATTEMPTS`] times, then fail. Whatever
///   held the pid first has exited, so only the newcomer matters;
/// - nothing holds the pid afterwards: whatever was there exited, so it
///   is gone, but a directory it was seen in is kept;
/// - an identity read failed otherwise: nothing is known about whose
///   verdict this was, nor whether an unseen newcomer now holds the pid,
///   so anything but a block becomes a failure. A directory is no
///   exception: it keeps one track, not the newcomer's.
pub(in super::super) fn observe(
    mut attempt: impl FnMut() -> (
        std::io::Result<Ident>,
        (Probe, Option<String>),
        std::io::Result<Ident>,
    ),
) -> (Option<Ident>, Probe, Option<String>) {
    let gone = |r: &std::io::Result<Ident>| {
        r.as_ref()
            .is_err_and(|e| e.raw_os_error() == Some(libc::ESRCH))
    };
    for _ in 0..OBSERVE_ATTEMPTS {
        let (before, (probe, name), after) = attempt();
        if let (Ok(b), Ok(a)) = (&before, &after)
            && a == b
        {
            return (Some(*a), probe, name);
        }
        if after.is_ok() && (before.is_ok() || gone(&before)) {
            continue;
        }
        let probe = match probe {
            Probe::Cwd(_) if gone(&after) => probe,
            _ if gone(&after) => Probe::Gone,
            Probe::Opaque | Probe::Failed => probe,
            _ => Probe::Failed,
        };
        return (None, probe, name);
    }
    (None, Probe::Failed, None)
}

/// Executables that only wrap a login session; see the module docs for
/// why each is safe to skip and why `sudo` and `su` are not here.
pub(in super::super) const SESSION_WRAPPERS: &[&str] = &["/usr/bin/login"];

/// `SF_RESTRICTED` from `<sys/stat.h>`: the file is protected by SIP.
/// Not in the `libc` release this workspace locks.
const SF_RESTRICTED: u32 = 0x0008_0000;

/// Is the refusing `row` a session wrapper past authentication? The
/// executable path is read after the probe, so it is trusted only if
/// the pid still names the same process afterwards.
pub(in super::super) fn wraps_session(row: &Row, rows: &[Row]) -> bool {
    let Some(me) = row.ident else { return false };
    let exe = exe_of(row.pid);
    let same = ident(row.pid).is_ok_and(|now| now == me);
    same && is_session_wrapper(exe.as_deref(), has_inspected_child(me, rows), os_sealed)
}

/// Did a child of `parent` give a verdict of its own? The child is
/// matched by its parent's unique id, which no other process can carry,
/// and only a stable identity counts. A working directory or a policy
/// hiding it is a verdict; a refusal, an exit or a read failure is not.
pub(in super::super) fn has_inspected_child(parent: Ident, rows: &[Row]) -> bool {
    parent.id != 0
        && rows.iter().any(|r| {
            r.ident.is_some_and(|c| c.parent == parent.id)
                && matches!(r.probe, Probe::Cwd(_) | Probe::Hidden)
        })
}

/// The skip rule on its own, so tests can drive every branch: the
/// running executable is a listed wrapper, the OS sealed that file, and
/// the process has a child.
pub(in super::super) fn is_session_wrapper(
    exe: Option<&Path>,
    has_child: bool,
    sealed: impl FnOnce(&Path) -> bool,
) -> bool {
    let Some(exe) = exe else { return false };
    has_child && SESSION_WRAPPERS.iter().any(|w| exe == Path::new(w)) && sealed(exe)
}

/// Root-owned, setuid and SIP-restricted: shipped by the OS, not put
/// there by anyone running as us.
pub(in super::super) fn os_sealed(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| {
        m.st_uid() == 0
            && m.st_mode() & libc::S_ISUID as u32 != 0
            && m.st_flags() & SF_RESTRICTED != 0
    })
}

/// The kernel's path of `pid`'s executable. Unlike `argv[0]` the process
/// cannot set it, and the kernel answers it for a refusing process.
pub(in super::super) fn exe_of(pid: libc::pid_t) -> Option<PathBuf> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `buf` holds `buf.len()` writable bytes.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&buf)))
}

/// The short command name in `info`.
fn comm(info: &ProcBsdShortInfo) -> Option<String> {
    let bytes: Vec<u8> = info
        .comm
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    Some(String::from_utf8_lossy(&bytes).into_owned()).filter(|n| !n.is_empty())
}

fn pids() -> Option<Vec<libc::pid_t>> {
    // SAFETY: a null buffer asks only for the count.
    let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if n <= 0 {
        return None;
    }
    let mut buf: Vec<libc::pid_t> = vec![0; n as usize + PID_SLACK];
    let bytes = (buf.len() * size_of::<libc::pid_t>()) as libc::c_int;
    // SAFETY: `buf` holds `bytes` writable bytes.
    let got = unsafe { libc::proc_listallpids(buf.as_mut_ptr().cast(), bytes) };
    if got <= 0 {
        return None;
    }
    buf.truncate((got as usize).min(buf.len()));
    Some(buf)
}

/// Inspect `pid`; `mine` are our own uids. The name is set only when
/// `pid` refused its directory, see [`inspect_refused`].
fn cwd_of(pid: libc::pid_t, mine: &[libc::uid_t]) -> (Probe, Option<String>) {
    // SAFETY: an all-zero proc_vnodepathinfo is a valid value.
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: `info` is `size` writable bytes of the flavor's struct.
    let got = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if got != size {
        return match pidinfo_error(got).raw_os_error() {
            Some(libc::ESRCH) => (Probe::Gone, None),
            Some(libc::EPERM) => inspect_refused(pid, mine),
            _ => (Probe::Failed, None),
        };
    }
    let raw = &info.pvi_cdir.vip_path;
    // SAFETY: `raw` is MAXPATHLEN initialized bytes; a path with no NUL
    // in them is rejected below rather than read past.
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(raw.as_ptr().cast(), size_of_val(raw)) };
    let Ok(path) = CStr::from_bytes_until_nul(bytes) else {
        return (Probe::Failed, None);
    };
    let probe = match path.to_bytes() {
        [] => Probe::Gone,
        p => Probe::Cwd(PathBuf::from(std::ffi::OsStr::from_bytes(p))),
    };
    (probe, None)
}

/// Classify a process whose working directory was refused to us. A
/// sandbox can refuse our own processes, so `EPERM` alone proves
/// nothing; see the module docs for the rule.
///
/// Alongside the verdict comes the command name. Owner and name come
/// from one `short_info` answer, so a pid reused after the scan cannot
/// lend the report another process's name.
pub(in super::super) fn inspect_refused(
    pid: libc::pid_t,
    mine: &[libc::uid_t],
) -> (Probe, Option<String>) {
    let info = short_info(pid);
    let name = info.as_ref().ok().and_then(comm);
    (
        judge(info.map(|i| owner(&i)), mine, || task_info(pid)),
        name,
    )
}

/// The refusal rule on its own, fed the owner query's result and a way
/// to ask the task-info question, so tests can drive every branch.
pub(in super::super) fn judge(
    owner: std::io::Result<[libc::uid_t; 3]>,
    mine: &[libc::uid_t],
    task_info: impl FnOnce() -> std::io::Result<()>,
) -> Probe {
    let gone = |e: &std::io::Error| e.raw_os_error() == Some(libc::ESRCH);
    match owner {
        Err(e) if gone(&e) => Probe::Gone,
        Err(_) => Probe::Opaque,
        Ok(ids) if !ids.iter().any(|id| mine.contains(id)) => Probe::Foreign,
        Ok(_) => match task_info() {
            Ok(()) => Probe::Hidden,
            Err(e) if gone(&e) => Probe::Gone,
            Err(_) => Probe::Opaque,
        },
    }
}

/// Does `pid` answer `PROC_PIDTASKINFO`? That flavor passes the same
/// uid check as the working-directory one, so an answer means only a
/// policy on the directory stood in the way.
pub(in super::super) fn task_info(pid: libc::pid_t) -> std::io::Result<()> {
    // SAFETY: an all-zero proc_taskinfo is a valid value.
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: `info` is `size` writable bytes of the flavor's struct.
    let got =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, (&raw mut info).cast(), size) };
    if got != size {
        return Err(pidinfo_error(got));
    }
    Ok(())
}

/// `PROC_PIDT_SHORTBSDINFO` from `<sys/proc_info.h>`. Not in the `libc`
/// release this workspace locks, so declared here; unlike
/// `PROC_PIDTBSDINFO`, the kernel answers it for other users' processes.
const PROC_PIDT_SHORTBSDINFO: libc::c_int = 13;

/// `struct proc_bsdshortinfo` from `<sys/proc_info.h>`.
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

const _: () = assert!(size_of::<ProcBsdShortInfo>() == 64);

/// When `pid` started, in microseconds since the epoch. Read through
/// `sysctl(KERN_PROC_PID)`, as `ps` does: it answers for processes that
/// refuse every `proc_pidinfo` flavor. The start time is the first
/// field of the `kinfo_proc` it fills, which the `libc` this workspace
/// locks does not declare.
pub(in super::super) fn started(pid: libc::pid_t) -> Option<u64> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    let mut len = 0usize;
    // SAFETY: a null buffer asks only for the size.
    let sized = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            4,
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if sized != 0 || len < size_of::<libc::timeval>() {
        return None;
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `buf` is `len` writable bytes; the kernel writes at most that.
    let got = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            4,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    // A pid that has exited answers with no bytes rather than an error.
    if got != 0 || len < size_of::<libc::timeval>() {
        return None;
    }
    // SAFETY: at least a `timeval` of initialized bytes; unaligned read.
    let tv: libc::timeval = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast()) };
    let secs = u64::try_from(tv.tv_sec).ok()?;
    let micros = u64::try_from(tv.tv_usec).ok()?;
    secs.checked_mul(1_000_000)?.checked_add(micros)
}

/// Effective, real and saved uids of `pid`.
pub(in super::super) fn uids(pid: libc::pid_t) -> std::io::Result<[libc::uid_t; 3]> {
    short_info(pid).map(|i| owner(&i))
}

fn owner(info: &ProcBsdShortInfo) -> [libc::uid_t; 3] {
    [info.uid, info.ruid, info.svuid]
}

/// `PROC_PIDUNIQIDENTIFIERINFO` from `<sys/proc_info.h>`. Not in the
/// `libc` release this workspace locks. Like the short info, the kernel
/// answers it for any process.
const PROC_PIDUNIQIDENTIFIERINFO: libc::c_int = 17;

/// `struct proc_uniqidentifierinfo` from `<sys/proc_info.h>`.
#[repr(C)]
struct ProcUniqIdentifierInfo {
    uuid: [u8; 16],
    uniqueid: u64,
    puniqueid: u64,
    idversion: i32,
    reserve2: u32,
    reserve3: u64,
    reserve4: u64,
}

const _: () = assert!(size_of::<ProcUniqIdentifierInfo>() == 56);

/// A process's identity for this boot. Unlike a pid it is never reused,
/// so two queries that return the same `id` were about one process.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(in super::super) struct Ident {
    pub(in super::super) id: u64,
    /// The `id` of the process that forked it.
    pub(in super::super) parent: u64,
}

pub(in super::super) fn ident(pid: libc::pid_t) -> std::io::Result<Ident> {
    // SAFETY: the struct is plain integers; all-zero is a valid value.
    let mut info: ProcUniqIdentifierInfo = unsafe { std::mem::zeroed() };
    let size = size_of::<ProcUniqIdentifierInfo>() as libc::c_int;
    // SAFETY: `info` is `size` writable bytes laid out as the flavor's
    // struct.
    let got = unsafe {
        libc::proc_pidinfo(
            pid,
            PROC_PIDUNIQIDENTIFIERINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if got != size {
        return Err(pidinfo_error(got));
    }
    if info.uniqueid == 0 {
        // Only the kernel task reads as 0; no process we probe does.
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "unique process id 0",
        ));
    }
    Ok(Ident {
        id: info.uniqueid,
        parent: info.puniqueid,
    })
}

/// Why a `proc_pidinfo` call returned `got` bytes instead of a whole
/// struct. `errno` is read only when it failed outright: a short
/// answer leaves it as an earlier call set it.
fn pidinfo_error(got: libc::c_int) -> std::io::Error {
    if got > 0 {
        return std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("proc_pidinfo answered {got} bytes, short of the struct"),
        );
    }
    std::io::Error::last_os_error()
}

fn short_info(pid: libc::pid_t) -> std::io::Result<ProcBsdShortInfo> {
    // SAFETY: the struct is plain integers; all-zero is a valid value.
    let mut info: ProcBsdShortInfo = unsafe { std::mem::zeroed() };
    let size = size_of::<ProcBsdShortInfo>() as libc::c_int;
    // SAFETY: `info` is `size` writable bytes laid out as the flavor's
    // struct.
    let got =
        unsafe { libc::proc_pidinfo(pid, PROC_PIDT_SHORTBSDINFO, 0, (&raw mut info).cast(), size) };
    if got != size {
        return Err(pidinfo_error(got));
    }
    Ok(info)
}
