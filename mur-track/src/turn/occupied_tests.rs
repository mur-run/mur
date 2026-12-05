//! The occupancy scan's policy, driven with injected probes so the result
//! does not depend on what else runs on the test machine (#2639).

use super::occupied::{Probe, classify, excuse, probe_all, shields};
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

fn opaque(pid: u32) -> super::occupied::OpaqueProcess {
    opaque_at(pid, 1)
}

fn opaque_at(pid: u32, id: u64) -> super::occupied::OpaqueProcess {
    super::occupied::OpaqueProcess {
        pid,
        name: None,
        token: Some(format!("{id:x}")),
    }
}

/// #2723 `--ignore-opaque`: excusing every opaque process makes the scan
/// complete again, so the tracks it saw nobody in can go.
#[test]
fn excusing_every_opaque_pid_completes_the_scan() {
    let (_td, t) = track();
    let mut scan = classify([Probe::Opaque], false);
    scan.opaque = vec![opaque(7)];
    excuse(&mut scan, &[opaque(7)]);
    assert!(scan.complete);
    assert!(scan.opaque.is_empty());
    assert_eq!(scan.vouch_lost, None);
    assert!(!shields(&t, &scan));
}

/// An opaque process the user did not vouch for still keeps everything.
#[test]
fn an_unexcused_opaque_pid_still_shields() {
    let (_td, t) = track();
    let mut scan = classify([Probe::Opaque, Probe::Opaque], false);
    scan.opaque = vec![opaque(7), opaque(8)];
    excuse(&mut scan, &[opaque(7)]);
    assert!(!scan.complete);
    assert_eq!(scan.opaque, vec![opaque(8)]);
    assert!(shields(&t, &scan));
}

/// A read failure is not a pid; no `--ignore-opaque` can excuse it.
#[test]
fn a_failed_read_is_never_excused() {
    let (_td, t) = track();
    let mut scan = classify([Probe::Opaque, Probe::Failed], false);
    scan.opaque = vec![opaque(7)];
    excuse(&mut scan, &[opaque(7)]);
    assert!(!scan.complete);
    assert!(shields(&t, &scan));
}

/// An incomplete scan that names no process (only a failure) stays
/// incomplete whatever is offered.
#[test]
fn excusing_nothing_named_changes_nothing() {
    let mut scan = classify([Probe::Failed], false);
    excuse(&mut scan, &[opaque(7)]);
    assert!(!scan.complete);
}

/// Review on #2727: a vouched process that has exited voids the vouch —
/// even when the scan is now complete — instead of being skipped.
#[test]
fn a_vouched_process_that_exited_voids_the_vouch() {
    let (_td, t) = track();
    let mut scan = classify([], false);
    assert!(scan.complete);
    excuse(&mut scan, &[opaque(7)]);
    assert!(!scan.complete);
    assert_eq!(scan.vouch_lost, Some(7));
    assert!(shields(&t, &scan));
}

/// Review on #2727: a pid now held by another process (another token) is
/// not the process the user vouched for, so it is not excused.
#[test]
fn a_reused_pid_is_not_excused() {
    let (_td, t) = track();
    let mut scan = classify([Probe::Opaque], false);
    scan.opaque = vec![opaque_at(7, 2)];
    excuse(&mut scan, &[opaque_at(7, 1)]);
    assert!(!scan.complete);
    assert_eq!(scan.vouch_lost, Some(7));
    assert_eq!(scan.opaque, vec![opaque_at(7, 2)]);
    assert!(shields(&t, &scan));
}

/// A process with no token cannot be told from a later one with its pid,
/// so it never matches a vouch.
#[test]
fn a_process_without_a_token_is_never_excused() {
    let mut scan = classify([Probe::Opaque], false);
    let unknown = super::occupied::OpaqueProcess {
        pid: 7,
        name: None,
        token: None,
    };
    scan.opaque = vec![unknown.clone()];
    excuse(&mut scan, &[unknown]);
    assert!(!scan.complete);
    assert_eq!(scan.vouch_lost, Some(7));
}

/// A refusal gets a token only when the pid kept the same id across the
/// inspection, and the boot is known; a pid reused mid-probe yields no
/// identity, so no later scan can excuse the newcomer (re-review on #2727).
#[test]
fn identity_is_kept_only_when_stable_across_the_probe() {
    use super::occupied::OpaqueProcess;
    let stable = OpaqueProcess::observed(7, None, Some(5), Some(5), Some("b"));
    assert_eq!(stable.token, Some(super::occupied::token("b", 5)));
    for (before, after, boot) in [
        (Some(5), Some(9), Some("b")),
        (Some(5), None, Some("b")),
        (None, Some(9), Some("b")),
        (None, None, Some("b")),
        (Some(5), Some(5), None),
    ] {
        let seen = OpaqueProcess::observed(7, None, before, after, boot);
        assert_eq!(seen.token, None, "{before:?} -> {after:?} on {boot:?}");
    }
}

/// Review on #2727: a token tells processes apart by id *and* boot, never
/// by a coarse clock, and is a fixed-width hex string the CLI accepts.
#[test]
fn tokens_differ_by_id_and_by_boot() {
    use super::occupied::token;
    let t = token("boot-a", 5);
    assert_eq!(t, token("boot-a", 5));
    assert_ne!(t, token("boot-a", 6));
    assert_ne!(t, token("boot-b", 5));
    assert!(
        t.len() == 16 && t.bytes().all(|b| b.is_ascii_hexdigit()),
        "{t}"
    );
    let v: super::reclaim::Vouch = format!("7:{t}").parse().unwrap();
    assert_eq!(v.token, t);
}

/// The first kernel whose pidfds live on pidfs (major, minor).
const PIDFS_SINCE: (u32, u32) = (6, 9);

/// Whether a kernel release string is at least `want`; `false` when the
/// string does not start with `major.minor`, so an odd release never
/// demands an identity.
fn kernel_at_least(release: &str, want: (u32, u32)) -> bool {
    let mut parts = release.trim().split(['.', '-']);
    let num = |p: Option<&str>| {
        p.map(|p| {
            p.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .and_then(|d| d.parse::<u32>().ok())
    };
    match (num(parts.next()), num(parts.next())) {
        (Some(major), Some(minor)) => (major, minor) >= want,
        _ => false,
    }
}

#[test]
fn kernel_release_compares_by_major_and_minor() {
    for (release, at_least) in [
        ("6.9.0", true),
        ("6.11.0-1015-azure\n", true),
        ("7.0", true),
        ("6.8.0-1021-azure", false),
        ("5.15.0", false),
        ("6.10rc1", true),
        ("", false),
        ("garbage", false),
    ] {
        assert_eq!(
            kernel_at_least(release, PIDFS_SINCE),
            at_least,
            "{release:?}"
        );
    }
}

/// Linux: a token comes from the pidfs inode, which is per process for
/// the boot. Where pidfs is not there (kernel < 6.9), no identity at all,
/// so nothing is vouchable — never a weaker stand-in.
#[cfg(target_os = "linux")]
#[test]
fn linux_identity_is_the_pidfs_inode_or_nothing() {
    use super::occupied::imp::identity;
    let me = std::process::id();
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let mine = identity(me);
    assert_eq!(mine, identity(me), "stable for one process");
    // A kernel with pidfs must yield one: a bug returning `None` there
    // would leave every process unvouchable and this test still green.
    /// Where Linux prints the running kernel's release, e.g. `6.11.0-1015-azure`.
    const OSRELEASE: &str = "/proc/sys/kernel/osrelease";
    let release = std::fs::read_to_string(OSRELEASE).unwrap();
    if kernel_at_least(&release, PIDFS_SINCE) && size_of::<libc::ino_t>() >= size_of::<u64>() {
        assert!(mine.is_some(), "pidfs kernel {release:?} gave no identity");
    }
    if let Some(id) = mine {
        let other = identity(child.id()).expect("pidfs is per process");
        assert_ne!(id, other);
    } else {
        assert_eq!(identity(child.id()), None, "no pidfs, no identity");
    }
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(identity(u32::MAX >> 1), None, "no such process");
}

#[cfg(target_os = "macos")]
mod macos;
