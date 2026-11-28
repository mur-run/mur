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

/// Another user's process, or one that has exited, is no reason to keep.
#[test]
fn foreign_and_gone_processes_are_skipped() {
    let (_td, t) = track();
    let scan = classify([Probe::Foreign, Probe::Gone], false);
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

#[cfg(target_os = "linux")]
mod linux {
    use super::super::occupied::{Probe, classify, imp, shields};
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    #[test]
    fn own_uids_are_read_from_status() {
        assert!(!imp::uids("self").unwrap().is_empty());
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

    /// qa's case on #2642: a child of ours enters a track and then makes
    /// itself nondumpable, so its `cwd` link refuses us while it runs under
    /// our uid. It must never pass for another user's process; the strict
    /// scan must keep the track.
    #[test]
    fn nondumpable_occupant_of_ours_shields_the_track() {
        let (_td, t) = super::track();
        let dir = CString::new(t.as_os_str().as_bytes()).unwrap();
        // SAFETY: the child only makes async-signal-safe syscalls on memory
        // prepared before the fork, then waits to be killed.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            unsafe {
                if libc::chdir(dir.as_ptr()) != 0 {
                    libc::_exit(1);
                }
                libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
                loop {
                    libc::pause();
                }
            }
        }
        let child = Child(pid);
        let mine = imp::uids("self").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        // Settled once the link refuses us — or, if we hold CAP_SYS_PTRACE
        // (root in a container), once it shows the child in the track.
        let probe = loop {
            let p = imp::probe(child.0 as u32, &mine);
            match &p {
                Probe::Opaque | Probe::Foreign => break p,
                Probe::Cwd(c) if c.starts_with(&t) => break p,
                Probe::Gone | Probe::Failed => panic!("child unreadable: {p:?}"),
                Probe::Cwd(_) => {}
            }
            assert!(Instant::now() < deadline, "child never settled: {p:?}");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_ne!(probe, Probe::Foreign, "our own child passed as a stranger");
        assert!(shields(&t, &classify([probe], false)));
        assert!(shields(&t, &super::super::occupied::scan()));
    }
}
