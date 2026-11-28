//! The occupancy scan's policy, driven with injected probes so the result
//! does not depend on what else runs on the test machine (#2639).

use super::occupied::{Probe, classify, probe_all, shields};
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;

fn track() -> (tempfile::TempDir, PathBuf) {
    let td = tempfile::tempdir().unwrap();
    let t = super::canonicalize(td.path()).unwrap().join("turn-x");
    std::fs::create_dir(&t).unwrap();
    (td, t)
}

/// A process of ours that refuses inspection might be inside the track, so
/// a strict scan keeps everything; only the test-only lenient mode skips it.
#[test]
fn opaque_process_of_ours_makes_the_scan_incomplete() {
    let (_td, t) = track();
    let strict = classify([Probe::Opaque], false);
    assert!(!strict.complete);
    assert!(shields(&t, &strict));
    let lenient = classify([Probe::Opaque], true);
    assert!(lenient.complete);
    assert!(!shields(&t, &lenient));
}

/// Another user's process, one that has exited, or one whose directory a
/// policy hid from us is no reason to keep.
#[test]
fn foreign_gone_and_hidden_processes_are_skipped() {
    let (_td, t) = track();
    let scan = classify([Probe::Foreign, Probe::Gone, Probe::Hidden], false);
    assert!(scan.complete);
    assert!(!shields(&t, &scan));
}

/// A failure is never excused, not even in lenient mode.
#[test]
fn failed_probe_is_incomplete_even_when_lenient() {
    assert!(!classify([Probe::Failed], true).complete);
}

/// Lenient mode still sees a process that can be inspected.
#[test]
fn lenient_scan_still_sees_an_occupant() {
    let (_td, t) = track();
    let scan = classify([Probe::Opaque, Probe::Cwd(t.join("sub"))], true);
    assert!(scan.complete);
    assert!(shields(&t, &scan));
}

/// An entry the process listing failed to yield is a failure, not a pid
/// that was silently never looked at; our own pid and non-pid entries are
/// skipped.
#[test]
fn listing_error_is_a_failed_probe() {
    let me = 7;
    let names: Vec<io::Result<OsString>> = vec![
        Ok("self".into()),
        Ok(me.to_string().into()),
        Ok("42".into()),
        Err(io::Error::other("readdir failed mid-listing")),
    ];
    let mut asked = Vec::new();
    let probes = probe_all(names, me, |pid| {
        asked.push(pid);
        Probe::Gone
    });
    assert_eq!(asked, vec![42]);
    assert_eq!(probes, vec![Probe::Gone, Probe::Failed]);
    assert!(!classify(probes, true).complete);
}

/// Only the effective uid decides whose a process is: a setuid `login`
/// keeps our real uid but runs as root, and is refused like a stranger.
#[test]
fn status_euid_is_the_second_uid_field() {
    use super::occupied::status_euid;
    let setuid = "Name:\tlogin\nUid:\t501\t0\t0\t0\nGid:\t20\t20\t20\t20\n";
    assert_eq!(status_euid(setuid), Some(0));
    assert_eq!(status_euid("Uid:\t1000\t1000\t1000\t1000\n"), Some(1000));
    assert_eq!(status_euid("Uid:\t1000\n"), None);
    assert_eq!(status_euid("Uid:\tx\ty\n"), None);
    assert_eq!(status_euid("Name:\tnone\n"), None);
}

#[cfg(target_os = "linux")]
mod linux {
    use super::super::occupied::{Probe, classify, imp, shields};
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn own_euid_is_read_from_status() {
        // SAFETY: geteuid has no preconditions.
        assert_eq!(imp::euid("self").unwrap(), unsafe { libc::geteuid() });
    }

    /// A forked child; SIGKILLed and reaped on drop.
    struct Child(libc::pid_t);

    impl Drop for Child {
        fn drop(&mut self) {
            // SAFETY: plain syscalls on a pid we forked.
            unsafe {
                libc::kill(self.0, libc::SIGKILL);
                libc::waitpid(self.0, std::ptr::null_mut(), 0);
            }
        }
    }

    /// Whether this process holds `CAP_SYS_PTRACE` (bit 19 of `CapEff`),
    /// which lets it read even a nondumpable process's `cwd` link.
    fn can_ptrace() -> bool {
        const CAP_SYS_PTRACE: u32 = 19;
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let hex = status
            .lines()
            .find_map(|l| l.strip_prefix("CapEff:"))
            .expect("CapEff line in /proc/self/status")
            .trim();
        (u64::from_str_radix(hex, 16).unwrap() >> CAP_SYS_PTRACE) & 1 == 1
    }

    /// What the child reports through the pipe before it parks.
    const READY: u8 = b'R';
    const CHDIR_FAILED: u8 = b'C';
    const PRCTL_FAILED: u8 = b'P';

    /// qa's case on #2642: a child of ours enters a track and then makes
    /// itself nondumpable, so its `cwd` link refuses us while it runs under
    /// our uid. It must never pass for another user's process; the strict
    /// scan must keep the track.
    ///
    /// The child reports over a pipe only after `prctl` succeeded, and the
    /// parent probes only after that report, so the probe can never land in
    /// the window between `chdir` and `prctl` where the link is still
    /// readable and the opaque path would go untested.
    #[test]
    fn nondumpable_occupant_of_ours_shields_the_track() {
        let (_td, t) = super::track();
        let dir = CString::new(t.as_os_str().as_bytes()).unwrap();
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` is a valid two-element array.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe failed");
        let (rx, tx) = (fds[0], fds[1]);
        // SAFETY: the child only makes async-signal-safe syscalls on memory
        // prepared before the fork, then waits to be killed.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            unsafe {
                libc::close(rx);
                let report = if libc::chdir(dir.as_ptr()) != 0 {
                    CHDIR_FAILED
                } else if libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) != 0 {
                    PRCTL_FAILED
                } else {
                    READY
                };
                libc::write(tx, (&report as *const u8).cast(), 1);
                libc::close(tx);
                if report != READY {
                    libc::_exit(1);
                }
                loop {
                    libc::pause();
                }
            }
        }
        let child = Child(pid);
        // SAFETY: closing our copy of the write end, so a child that dies
        // before reporting shows up as EOF instead of a hang.
        unsafe { libc::close(tx) };
        let mut report = 0u8;
        // SAFETY: reading one byte into a local; `rx` is ours.
        let n = unsafe { libc::read(rx, (&mut report as *mut u8).cast(), 1) };
        // SAFETY: `rx` is ours and no longer used.
        unsafe { libc::close(rx) };
        assert_eq!(n, 1, "child exited without reporting");
        assert_eq!(report, READY, "child setup failed: {:?}", report as char);

        let mine = imp::euid("self").unwrap();
        let probe = imp::probe(child.0 as u32, mine);
        assert_ne!(probe, Probe::Foreign, "our own child passed as a stranger");
        if can_ptrace() {
            // Root in a container reads the link regardless of dumpability.
            assert!(
                matches!(&probe, Probe::Cwd(c) if c.starts_with(&t)),
                "with CAP_SYS_PTRACE the child must read as in the track: {probe:?}"
            );
        } else {
            assert_eq!(probe, Probe::Opaque, "nondumpable child of ours");
        }
        assert!(shields(&t, &classify([probe], false)));
        assert!(shields(&t, &super::super::occupied::scan()));
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::super::occupied::{Probe, imp};

    fn mine() -> [libc::uid_t; 3] {
        imp::uids(std::process::id() as libc::pid_t).unwrap()
    }

    #[test]
    fn own_uids_are_read_from_bsdinfo() {
        // SAFETY: plain getters.
        let (uid, euid) = unsafe { (libc::getuid(), libc::geteuid()) };
        let ids = mine();
        assert!(ids.contains(&uid) && ids.contains(&euid), "{ids:?}");
    }

    fn denied() -> std::io::Result<()> {
        Err(std::io::Error::from_raw_os_error(libc::EPERM))
    }

    fn exited() -> std::io::Error {
        std::io::Error::from_raw_os_error(libc::ESRCH)
    }

    /// A process of ours that answers the task-info query was refused only
    /// by a policy on its directory (a sandboxed scanner, #2642): skipped.
    #[test]
    fn readable_process_of_ours_is_hidden() {
        assert_eq!(imp::judge(Ok(501), &[501], || Ok(())), Probe::Hidden);
        let me = std::process::id() as libc::pid_t;
        assert_eq!(imp::refused(me, &mine()), Probe::Hidden);
    }

    /// A process of ours that refuses the task-info query too might be
    /// anywhere, so it must never be skipped.
    #[test]
    fn unreadable_process_of_ours_is_opaque() {
        assert_eq!(imp::judge(Ok(501), &[501], denied), Probe::Opaque);
    }

    /// No owner, no verdict: the scan fails closed.
    #[test]
    fn unknown_owner_is_opaque() {
        let owner = Err(std::io::Error::from_raw_os_error(libc::EPERM));
        assert_eq!(imp::judge(owner, &[501], || Ok(())), Probe::Opaque);
    }

    /// The effective uid decides: `login` keeps our real uid but runs as
    /// root, and the task-info question is never asked of a stranger.
    #[test]
    fn foreign_effective_uid_is_foreign() {
        let probe = imp::judge(Ok(0), &[501, 501, 501], || unreachable!());
        assert_eq!(probe, Probe::Foreign);
    }

    #[test]
    fn exit_during_either_query_is_gone() {
        assert_eq!(imp::judge(Err(exited()), &[501], || Ok(())), Probe::Gone);
        assert_eq!(imp::judge(Ok(501), &[501], || Err(exited())), Probe::Gone);
    }

    /// pid 1 runs as root, so a refusal from it is a stranger's.
    #[test]
    fn refusing_process_of_another_user_is_foreign() {
        // SAFETY: plain getter.
        if unsafe { libc::geteuid() } == 0 {
            return; // as root, pid 1's uid is ours
        }
        assert_eq!(imp::refused(1, &mine()), Probe::Foreign);
    }

    #[test]
    fn refusing_process_that_exited_is_gone() {
        // SAFETY: the child exits at once; we reap it before probing.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            unsafe { libc::_exit(0) };
        }
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
        assert_eq!(imp::refused(pid, &mine()), Probe::Gone);
    }
}
