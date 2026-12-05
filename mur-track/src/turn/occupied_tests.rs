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
    let scan = classify([Probe::Failed], true);
    assert!(!scan.complete);
    assert!(scan.failed);
}

/// Review on #2725: an opaque process and a failed probe in one scan are
/// two causes; the failure is recorded even though a pid can be named.
#[test]
fn failed_probe_is_recorded_next_to_an_opaque_one() {
    let both = classify([Probe::Opaque, Probe::Failed], false);
    assert!(!both.complete);
    assert!(both.failed);
    let opaque_only = classify([Probe::Opaque], false);
    assert!(!opaque_only.complete);
    assert!(!opaque_only.failed);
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

/// Every uid on the `Uid:` line is read; a malformed line is no answer.
#[test]
fn status_uids_reads_the_whole_uid_line() {
    use super::occupied::status::uids;
    let setuid = "Name:\tlogin\nUid:\t501\t0\t0\t0\nGid:\t20\t20\t20\t20\n";
    assert_eq!(uids(setuid), Some([501, 0, 0, 0]));
    assert_eq!(uids("Uid:\t1000\t1000\t1000\t1000\n"), Some([1000; 4]));
    assert_eq!(uids("Uid:\t1000\tx\n"), None);
    assert_eq!(uids("Uid:\t\n"), None);
    assert_eq!(uids("Name:\tnone\n"), None);
}

/// Review on #2725: the name reported for an opaque process is read from
/// the same `status` text that judged it, never from a second lookup.
#[test]
fn status_name_reads_the_name_line() {
    use super::occupied::status::name;
    assert_eq!(
        name("Name:\tlogin\nUid:\t501\t0\t0\t0\n").as_deref(),
        Some("login")
    );
    assert_eq!(name("Name:\t\nUid:\t1\n"), None);
    assert_eq!(name("Uid:\t1000\n"), None);
}

/// Review on #2649: a `Uid:` line holding fewer (or more) than the four
/// uids is not a full answer. The missing slots might hold ours, so a
/// short line must never let a process pass for another user's.
#[test]
fn uid_line_without_exactly_four_uids_is_no_answer() {
    use super::occupied::status::{judge, uids};
    for line in [
        "Uid:\t0\n",
        "Uid:\t0\t0\n",
        "Uid:\t0\t0\t0\n",
        "Uid:\t0\t0\t0\t0\t0\n",
    ] {
        assert_eq!(uids(line), None, "{line:?}");
        assert_eq!(judge(Ok(line.to_owned()), &ME), Probe::Opaque, "{line:?}");
    }
}

const ME: [u32; 4] = [501; 4];

/// The reviewer's case on #2642: a child of ours enters a track, then execs
/// a setuid helper. The helper keeps our real uid and the track as its
/// working directory, but runs as root, so its `cwd` link refuses us. It
/// shares a uid with us, so it must stay opaque and keep the track.
#[test]
fn setuid_occupant_of_ours_shields_the_track() {
    use super::occupied::status::judge;
    let (_td, t) = track();
    let helper = Ok("Name:\thelper\nUid:\t501\t0\t0\t0\n".to_owned());
    let probe = judge(helper, &ME);
    assert_eq!(probe, Probe::Opaque, "setuid helper of ours");
    assert!(shields(&t, &classify([probe], false)));
}

/// Only a process that shares none of our uids is another user's.
#[test]
fn process_sharing_no_uid_is_foreign() {
    use super::occupied::status::judge;
    let root = Ok("Uid:\t0\t0\t0\t0\n".to_owned());
    assert_eq!(judge(root, &ME), Probe::Foreign);
    // Our uid in the saved or filesystem slot alone is enough to keep it.
    let saved = Ok("Uid:\t0\t0\t501\t0\n".to_owned());
    assert_eq!(judge(saved, &ME), Probe::Opaque);
}

/// No owner, no verdict; an exit while reading is just gone.
#[test]
fn unreadable_status_is_opaque_and_vanished_is_gone() {
    use super::occupied::status::judge;
    let denied = Err(io::Error::from(io::ErrorKind::PermissionDenied));
    assert_eq!(judge(denied, &ME), Probe::Opaque);
    assert_eq!(judge(Ok("Uid:\tx\n".to_owned()), &ME), Probe::Opaque);
    let exited = Err(io::Error::from(io::ErrorKind::NotFound));
    assert_eq!(judge(exited, &ME), Probe::Gone);
}

#[cfg(target_os = "linux")]
mod linux {
    use super::super::occupied::{Probe, classify, imp, shields};
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn own_uids_are_read_from_status() {
        // SAFETY: plain getters.
        let (uid, euid) = unsafe { (libc::getuid(), libc::geteuid()) };
        let ids = imp::uids("self").unwrap();
        assert_eq!(ids.len(), 4, "{ids:?}");
        assert!(ids.contains(&uid) && ids.contains(&euid), "{ids:?}");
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

        let mine = imp::uids("self").unwrap();
        let (probe, name) = imp::inspect(child.0 as u32, &mine);
        assert_ne!(probe, Probe::Foreign, "our own child passed as a stranger");
        if probe == Probe::Opaque {
            // Review on #2725: the name comes with the verdict. A forked
            // child carries the name of the thread that forked it, which
            // under the test harness is the test's thread, not `main`.
            let comm = std::fs::read_to_string("/proc/thread-self/comm").unwrap();
            assert_eq!(name.as_deref(), Some(comm.trim_end()));
        }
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

/// Review on #2649: the setuid-helper case with real processes, through
/// the production probe and scan. Changing credentials needs root, so
/// without it the test reports itself skipped (CI runners are not root;
/// run it as root, e.g. in a container, to exercise it). A root that still
/// cannot change credentials (no `CAP_SETUID`/`CAP_SETGID`, or no mapping
/// for uid 65534 in its user namespace) is skipped the same way.
///
/// As root, spawn an occupant inside the track with real uid
/// [`linux_live::UNPRIVILEGED`] and effective and saved uid 0, exactly the
/// credentials a setuid-root helper exec'd by that user holds. Then rerun
/// this test binary as that user (the scanner side,
/// [`linux_live::scanner_side`]): the occupant's `cwd` link must refuse it,
/// the occupant shares its real uid, so the probe must be opaque and the
/// strict scan must keep the track.
#[cfg(target_os = "linux")]
mod linux_live {
    use super::super::occupied::{Probe, imp, scan, shields};
    use std::os::unix::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Child, Command};

    /// The unprivileged user both sides share: `nobody`, which every Linux
    /// system defines and which owns nothing a test could disturb.
    pub(super) const UNPRIVILEGED: u32 = 65534;
    const OCCUPANT_ENV: &str = "MUR_TEST_LIVE_OCCUPANT_PID";
    const TRACK_ENV: &str = "MUR_TEST_LIVE_TRACK";
    const SCANNER_TEST: &str = "turn::occupied_tests::linux_live::scanner_side";
    /// The occupant just has to outlive the test; it is killed on drop.
    const OCCUPANT_SECS: &str = "600";

    struct Occupant(Child);

    impl Drop for Occupant {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Whether a failed credential change means this root cannot change
    /// credentials at all (no `CAP_SETUID`/`CAP_SETGID`: `EPERM`; no
    /// mapping for [`UNPRIVILEGED`] in a user namespace: `EINVAL`), which
    /// is an environment limit to skip on, not a regression.
    fn cannot_change_credentials(e: &std::io::Error) -> bool {
        matches!(e.raw_os_error(), Some(libc::EPERM | libc::EINVAL))
    }

    fn skip(reason: &str) {
        eprintln!("SKIPPED setuid_helper_of_ours_shields_the_track_live: {reason}");
    }

    #[test]
    fn setuid_helper_of_ours_shields_the_track_live() {
        // SAFETY: plain getter.
        if unsafe { libc::geteuid() } != 0 {
            return skip("needs root to change credentials");
        }
        let (td, t) = super::track();
        // Let the scanner side reach the track's path for canonicalizing.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(td.path(), std::fs::Permissions::from_mode(0o755)).unwrap();

        // `spawn` returns only after the exec succeeded, so the occupant
        // already sits in the track with its final credentials.
        let mut cmd = Command::new("sleep");
        cmd.arg(OCCUPANT_SECS).current_dir(&t);
        // SAFETY: setresuid is async-signal-safe; nothing else runs here.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setresuid(UNPRIVILEGED, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let occupant = match cmd.spawn() {
            Ok(child) => Occupant(child),
            Err(e) if cannot_change_credentials(&e) => {
                return skip(&format!(
                    "root here cannot setresuid({UNPRIVILEGED}, 0, 0): {e}"
                ));
            }
            Err(e) => panic!("spawn occupant: {e}"),
        };
        let pid = occupant.0.id();

        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        let ids = super::super::occupied::status::uids(&status).unwrap();
        assert_eq!(ids, [UNPRIVILEGED, 0, 0, 0], "occupant credentials");
        // Its `cwd` may refuse even root (a container drops
        // CAP_SYS_PTRACE); `spawn` failing on a bad `chdir` already proves
        // it sits in the track. Check when the link is readable.
        if let Ok(cwd) = std::fs::read_link(format!("/proc/{pid}/cwd")) {
            assert_eq!(cwd, t, "occupant is inside the track");
        }

        let out = match Command::new(std::env::current_exe().unwrap())
            .args(["--exact", SCANNER_TEST, "--ignored", "--nocapture"])
            .env(OCCUPANT_ENV, pid.to_string())
            .env(TRACK_ENV, &t)
            .uid(UNPRIVILEGED)
            .gid(UNPRIVILEGED)
            .output()
        {
            Ok(out) => out,
            Err(e) if cannot_change_credentials(&e) => {
                return skip(&format!(
                    "root here cannot switch to uid/gid {UNPRIVILEGED}: {e}"
                ));
            }
            Err(e) => panic!("run scanner side: {e}"),
        };
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "scanner side failed:\n{log}");
        assert!(log.contains("1 passed"), "scanner side did not run:\n{log}");
    }

    /// The scanner half of the test above, run only by it, as
    /// [`UNPRIVILEGED`].
    #[test]
    #[ignore = "driven by setuid_helper_of_ours_shields_the_track_live"]
    fn scanner_side() {
        let (Ok(pid), Ok(track)) = (std::env::var(OCCUPANT_ENV), std::env::var(TRACK_ENV)) else {
            return; // run directly, not by the driver: nothing to check
        };
        let pid: u32 = pid.parse().unwrap();
        let track = PathBuf::from(track);
        let mine = imp::uids("self").unwrap();
        assert_eq!(mine, [UNPRIVILEGED; 4], "scanner credentials");
        let refused = std::fs::read_link(format!("/proc/{pid}/cwd")).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied);
        let probe = imp::inspect(pid, &mine).0;
        assert_eq!(probe, Probe::Opaque, "setuid helper of ours");
        assert!(
            shields(&track, &scan()),
            "the strict scan must keep the track"
        );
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
        assert_eq!(imp::judge(Ok([501; 3]), &[501], || Ok(())), Probe::Hidden);
        let me = std::process::id() as libc::pid_t;
        assert_eq!(imp::inspect_refused(me, &mine()).0, Probe::Hidden);
    }

    /// A process of ours that refuses the task-info query too might be
    /// anywhere, so it must never be skipped.
    #[test]
    fn unreadable_process_of_ours_is_opaque() {
        assert_eq!(imp::judge(Ok([501; 3]), &[501], denied), Probe::Opaque);
    }

    /// No owner, no verdict: the scan fails closed.
    #[test]
    fn unknown_owner_is_opaque() {
        let owner = Err(std::io::Error::from_raw_os_error(libc::EPERM));
        assert_eq!(imp::judge(owner, &[501], || Ok(())), Probe::Opaque);
    }

    /// Only a process that shares none of our uids is a stranger's, and the
    /// task-info question is never asked of one.
    #[test]
    fn process_sharing_no_uid_is_foreign() {
        let probe = imp::judge(Ok([0, 0, 0]), &[501, 501, 501], || unreachable!());
        assert_eq!(probe, Probe::Foreign);
    }

    /// The reviewer's case on #2642: a setuid helper a child of ours exec'd
    /// inside a track runs as root but keeps our real uid. The kernel then
    /// refuses the task-info query too (same uid check), so it is opaque,
    /// never skipped.
    #[test]
    fn setuid_occupant_of_ours_is_opaque() {
        let helper = [0, 501, 0]; // effective, real, saved
        assert_eq!(
            imp::judge(Ok(helper), &[501, 501, 501], denied),
            Probe::Opaque
        );
    }

    #[test]
    fn exit_during_either_query_is_gone() {
        assert_eq!(imp::judge(Err(exited()), &[501], || Ok(())), Probe::Gone);
        assert_eq!(
            imp::judge(Ok([501; 3]), &[501], || Err(exited())),
            Probe::Gone
        );
    }

    /// pid 1 runs as root, so a refusal from it is a stranger's.
    #[test]
    fn refusing_process_of_another_user_is_foreign() {
        // SAFETY: plain getter.
        if unsafe { libc::geteuid() } == 0 {
            return; // as root, pid 1's uid is ours
        }
        assert_eq!(imp::inspect_refused(1, &mine()).0, Probe::Foreign);
    }

    fn sealed(_: &std::path::Path) -> bool {
        true
    }

    /// #2723: the setuid `login` behind a terminal tab, past authentication,
    /// does no work in a track; its shell child is inspected on its own.
    #[test]
    fn session_wrapper_with_child_is_skipped() {
        let login = Some(std::path::Path::new("/usr/bin/login"));
        assert!(imp::is_session_wrapper(login, true, sealed));
        let scan = super::super::occupied::classify([Probe::Wrapper], false);
        assert!(scan.complete, "a wrapper must not make the scan incomplete");
    }

    /// Each guard alone keeps the process opaque.
    #[test]
    fn session_wrapper_rule_is_narrow() {
        let p = |s: &'static str| Some(std::path::Path::new(s));
        // Still at its password prompt, in the directory it started in.
        assert!(!imp::is_session_wrapper(p("/usr/bin/login"), false, sealed));
        // Its child runs as root and is skipped, so the parent must keep it.
        assert!(!imp::is_session_wrapper(p("/usr/bin/sudo"), true, sealed));
        assert!(!imp::is_session_wrapper(p("/usr/bin/su"), true, sealed));
        // A lookalike anywhere else, or a file the OS did not seal.
        assert!(!imp::is_session_wrapper(
            p("/tmp/usr/bin/login"),
            true,
            sealed
        ));
        assert!(!imp::is_session_wrapper(p("/usr/bin/login"), true, |_| {
            false
        }));
        // The kernel would not name the executable.
        assert!(!imp::is_session_wrapper(None, true, sealed));
    }

    /// The seal check reads the real file: macOS ships `login` root-owned,
    /// setuid and SIP-restricted; a file we can write is none of those.
    #[test]
    fn os_sealed_tells_shipped_login_from_a_copy() {
        let login = std::path::Path::new("/usr/bin/login");
        if login.exists() {
            assert!(imp::os_sealed(login));
        }
        let td = tempfile::tempdir().unwrap();
        let copy = td.path().join("login");
        std::fs::write(&copy, b"").unwrap();
        assert!(!imp::os_sealed(&copy));
        assert!(!imp::os_sealed(&td.path().join("missing")));
    }

    #[test]
    fn exe_of_names_the_running_binary() {
        let me = imp::exe_of(std::process::id() as libc::pid_t).unwrap();
        let want = std::env::current_exe().unwrap().canonicalize().unwrap();
        assert_eq!(me.canonicalize().unwrap(), want);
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
        assert_eq!(imp::inspect_refused(pid, &mine()), (Probe::Gone, None));
    }

    /// Review on #2725: the name comes from the same `short_info` answer
    /// as the owner, through the real kernel query — pid 1 is `launchd`.
    #[test]
    fn refused_process_name_comes_with_the_verdict() {
        // SAFETY: plain getter.
        if unsafe { libc::geteuid() } == 0 {
            return; // as root, pid 1's uid is ours
        }
        let (probe, name) = imp::inspect_refused(1, &mine());
        assert_eq!(probe, Probe::Foreign);
        assert_eq!(name.as_deref(), Some("launchd"));
    }

    fn row(pid: i32, ident: Option<imp::Ident>, probe: Probe) -> imp::Row {
        imp::Row {
            pid,
            ident,
            probe,
            name: None,
        }
    }

    fn id(id: u64, parent: u64) -> Option<imp::Ident> {
        Some(imp::Ident { id, parent })
    }

    /// Review on #2726: only a child that gave a verdict, matched by its
    /// parent's unique id with a stable identity of its own, proves the
    /// session is inspected.
    #[test]
    fn wrapper_needs_an_inspected_child() {
        let parent = imp::Ident { id: 10, parent: 1 };
        let cwd = || Probe::Cwd("/x".into());
        let has = |rows: &[imp::Row]| imp::has_inspected_child(parent, rows);
        assert!(has(&[row(7, id(11, 10), cwd())]));
        assert!(has(&[row(7, id(11, 10), Probe::Hidden)]));
        // A child that refused, exited or could not be read is no verdict.
        for p in [Probe::Opaque, Probe::Gone, Probe::Failed, Probe::Foreign] {
            assert!(!has(&[row(7, id(11, 10), p)]));
        }
        // Its identity changed during the probe: maybe another process.
        assert!(!has(&[row(7, None, cwd())]));
        // A child of whatever held the parent's pid before: another id.
        assert!(!has(&[row(7, id(11, 9), cwd())]));
        // The parent is not its own child.
        assert!(!has(&[row(8, id(10, 1), cwd())]));
    }

    /// The wrapper's own identity must hold, or nothing is trusted.
    #[test]
    fn wrapper_with_unstable_identity_stays_opaque() {
        let me = std::process::id() as libc::pid_t;
        let child = row(7, id(99, 1), Probe::Cwd("/x".into()));
        assert!(!imp::wraps_session(&row(me, None, Probe::Opaque), &[child]));
    }

    /// The unique id is stable and links a child to its parent.
    #[test]
    fn ident_links_child_to_parent() {
        let me = std::process::id() as libc::pid_t;
        let a = imp::ident(me).unwrap();
        assert_eq!(a, imp::ident(me).unwrap());
        // SAFETY: plain getter.
        let ppid = unsafe { libc::getppid() };
        assert_eq!(a.parent, imp::ident(ppid).unwrap().id);
        let mut c = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let ci = imp::ident(c.id() as libc::pid_t).unwrap();
        c.kill().unwrap();
        c.wait().unwrap();
        assert_eq!(ci.parent, a.id);
        let err = imp::ident(c.id() as libc::pid_t).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ESRCH));
    }

    /// The production scan sees a child of ours with a stable identity
    /// whose parent is us, the evidence a wrapper check relies on.
    #[test]
    fn rows_bind_a_live_child_to_its_parent() {
        let td = tempfile::tempdir().unwrap();
        let mut c = std::process::Command::new("/bin/sleep")
            .arg("30")
            .current_dir(td.path())
            .spawn()
            .unwrap();
        let me = std::process::id();
        let rows = imp::rows(me).unwrap();
        c.kill().unwrap();
        c.wait().unwrap();
        let mine = imp::ident(me as libc::pid_t).unwrap();
        let r = rows.iter().find(|r| r.pid == c.id() as i32).unwrap();
        assert_eq!(r.ident.map(|i| i.parent), Some(mine.id));
        let want = td.path().canonicalize().unwrap();
        assert!(
            matches!(&r.probe, Probe::Cwd(p) if *p == want),
            "{:?}",
            r.probe
        );
        assert!(imp::has_inspected_child(mine, &rows));
    }

    /// End to end, through the real `login` (#2723, review on #2726): a
    /// login that stays in a track while its session moved elsewhere is a
    /// wrapper, and the track is no longer shielded by it. That is the
    /// accepted exception the module docs describe, pinned here so a change
    /// to it is a deliberate one. Skips, saying why, when this machine
    /// cannot run the setup.
    #[test]
    fn real_login_left_in_a_track_is_a_wrapper() {
        let skip = |why: &str| eprintln!("SKIP real_login_left_in_a_track_is_a_wrapper: {why}");
        // SAFETY: plain getter.
        if unsafe { libc::geteuid() } == 0 {
            return skip("as root, login runs as us and is not opaque");
        }
        let login = std::path::Path::new(imp::SESSION_WRAPPERS[0]);
        if !imp::os_sealed(login) {
            return skip("no OS-sealed /usr/bin/login");
        }
        let Ok(user) = std::env::var("USER") else {
            return skip("USER is not set");
        };
        let track = tempfile::tempdir().unwrap();
        let spawned = std::process::Command::new(login)
            .args(["-pfq", &user, "/bin/sh", "-c", "cd / && exec /bin/sleep 30"])
            .current_dir(track.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        let mut login_proc = match spawned {
            Ok(c) => c,
            Err(e) => return skip(&format!("cannot start login: {e}")),
        };
        let pid = login_proc.id() as i32;
        let mut seen = None;
        for _ in 0..50 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let rows = imp::rows(std::process::id()).unwrap();
            let Some(me) = rows.iter().find(|r| r.pid == pid) else {
                break;
            };
            let child_moved = me.ident.is_some_and(|m| {
                rows.iter().any(|r| {
                    r.ident.is_some_and(|c| c.parent == m.id)
                        && matches!(&r.probe, Probe::Cwd(p) if p == std::path::Path::new("/"))
                })
            });
            if child_moved {
                seen = Some(rows);
                break;
            }
        }
        let _ = login_proc.kill();
        let _ = login_proc.wait();
        let Some(rows) = seen else {
            return skip("login did not start its session here (no login session for this user?)");
        };
        let me = rows.iter().find(|r| r.pid == pid).unwrap();
        assert_eq!(me.probe, Probe::Wrapper, "login past authentication");
        let probes = rows.into_iter().map(|r| r.probe);
        let scan = super::super::occupied::classify(probes, true);
        let track = track.path().canonicalize().unwrap();
        assert!(
            !scan.cwds.iter().any(|c| c.starts_with(&track)),
            "the accepted exception: login's own directory does not shield"
        );
    }
}
