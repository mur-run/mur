//! Which turn tracks a live process is still working in (#2639).
//!
//! The reclaimer's ownership and age checks read files git and the runtime
//! write; neither proves nobody is inside the track right now. A shell, a
//! build, or a sub-agent whose working directory is a track would be left
//! standing in a deleted directory. Before reclaiming, ask the OS for every
//! visible process's current directory and keep any track one of them sits
//! in.
//!
//! Only the working directory is checked, not open files: it is one cheap
//! query per process, and it is what a process "in" a track has.
//!
//! The guarantee is best-effort, and its edges are explicit:
//! - Another user's processes are not described without privilege and are
//!   not seen. Only that case is tolerated.
//! - Any other failure to inspect (an unreadable `/proc`, a same-user
//!   process the OS refuses to describe) makes the scan *incomplete*, and an
//!   incomplete scan shields every track: when we cannot tell, we keep.
//! - A process can still enter a track between the scan and the removal.
//!   [`super::reclaim::reclaim`] rescans right before it deletes, which
//!   narrows that window to a few syscalls; it cannot close it, because
//!   that needs whoever creates the track to take part.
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
}

pub(super) fn scan() -> Scan {
    imp::scan(std::process::id())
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

#[cfg(target_os = "linux")]
mod imp {
    use super::Scan;
    use std::io::ErrorKind;
    use std::os::unix::fs::MetadataExt;

    pub(super) fn scan(me: u32) -> Scan {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Scan {
                cwds: Vec::new(),
                complete: false,
            };
        };
        // Our own uid, read from procfs so no libc binding is needed. If even
        // that is unreadable, nothing below can be trusted.
        let Ok(uid) = std::fs::metadata("/proc/self").map(|m| m.uid()) else {
            return Scan {
                cwds: Vec::new(),
                complete: false,
            };
        };
        let mut out = Scan {
            cwds: Vec::new(),
            complete: true,
        };
        for e in entries.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
                continue;
            };
            if pid == me {
                continue;
            }
            match std::fs::read_link(format!("/proc/{pid}/cwd")) {
                Ok(c) => out.cwds.push(c),
                // Exited between listing and reading.
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(_) => {
                    // Only a process of someone else may refuse us; one of
                    // ours that does (or that vanished mid-check) leaves the
                    // scan incomplete.
                    let theirs = std::fs::metadata(format!("/proc/{pid}"))
                        .map(|m| m.uid() != uid)
                        .unwrap_or(false);
                    if !theirs {
                        out.complete = false;
                    }
                }
            }
        }
        out
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::Scan;
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    /// Slack added to the pid buffer: processes started between sizing the
    /// buffer and filling it.
    const PID_SLACK: usize = 64;

    pub(super) fn scan(me: u32) -> Scan {
        let Some(pids) = pids() else {
            return Scan {
                cwds: Vec::new(),
                complete: false,
            };
        };
        let mut out = Scan {
            cwds: Vec::new(),
            complete: true,
        };
        for pid in pids.into_iter().filter(|&p| p > 0 && p as u32 != me) {
            match cwd_of(pid) {
                Ok(Some(c)) => out.cwds.push(c),
                Ok(None) => {}
                Err(()) => out.complete = false,
            }
        }
        out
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

    /// `Ok(None)`: nothing to report for this pid (exited, or another
    /// user's and so not ours to see). `Err`: the OS refused for a reason
    /// that leaves the scan unreliable.
    fn cwd_of(pid: libc::pid_t) -> Result<Option<PathBuf>, ()> {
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
            return match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ESRCH) | Some(libc::EPERM) => Ok(None),
                _ => Err(()),
            };
        }
        let raw = &info.pvi_cdir.vip_path;
        // SAFETY: `raw` is MAXPATHLEN initialized bytes; a path with no NUL
        // in them is rejected below rather than read past.
        let bytes: &[u8] =
            unsafe { std::slice::from_raw_parts(raw.as_ptr().cast(), size_of_val(raw)) };
        let Ok(path) = CStr::from_bytes_until_nul(bytes) else {
            return Err(());
        };
        let path = path.to_bytes();
        Ok((!path.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(path))))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::Scan;

    pub(super) fn scan(_me: u32) -> Scan {
        Scan {
            cwds: Vec::new(),
            complete: true,
        }
    }
}
