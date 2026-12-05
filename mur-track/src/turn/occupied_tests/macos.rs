//! macOS-only scan tests: refusals, unique process ids, the login wrapper.

use super::super::occupied::{Probe, imp};
use std::io;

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

/// Set (CI does) to turn every skip of the real-login test into a failure:
/// test output is swallowed on a pass, so a skip there would be a green
/// that proved nothing.
const REQUIRE_LOGIN_ENV: &str = "MUR_TEST_REQUIRE_LOGIN";

/// How long the real-login test waits for the session to come up.
const LOGIN_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
const LOGIN_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// End to end, through the real `login` (#2723, review on #2726): a
/// login that stays in a track while its session moved elsewhere is a
/// wrapper, and the track is no longer shielded by it. That is the
/// accepted exception the module docs describe, pinned here so a change
/// to it is a deliberate one.
///
/// It skips only when this machine provably cannot run the setup: we are
/// root, there is no OS-sealed `login`, or the OS refused to run it. Once
/// `login` runs, a session that never shows up, or a scan that does not
/// call it a wrapper, is a failure, never a skip.
#[test]
fn real_login_left_in_a_track_is_a_wrapper() {
    let skip = |why: &str| {
        assert!(
            std::env::var_os(REQUIRE_LOGIN_ENV).is_none(),
            "{REQUIRE_LOGIN_ENV} is set, but the setup cannot run: {why}"
        );
        eprintln!("SKIP real_login_left_in_a_track_is_a_wrapper: {why}");
    };
    // SAFETY: plain getter.
    if unsafe { libc::geteuid() } == 0 {
        return skip("as root, login runs as us and is not opaque");
    }
    let login = std::path::Path::new(imp::SESSION_WRAPPERS[0]);
    if !imp::os_sealed(login) {
        return skip("no OS-sealed /usr/bin/login");
    }
    // SAFETY: plain getter; the name is copied before anything else runs.
    let user = unsafe {
        let pw = libc::getpwuid(libc::getuid());
        assert!(!pw.is_null(), "no passwd entry for our uid");
        std::ffi::CStr::from_ptr((*pw).pw_name)
            .to_string_lossy()
            .into_owned()
    };
    let track = tempfile::tempdir().unwrap();
    let spawned = std::process::Command::new(login)
        .args(["-pfq", &user, "/bin/sh", "-c", "cd / && exec /bin/sleep 30"])
        .current_dir(track.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn();
    let mut login_proc = match spawned {
        Ok(c) => c,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            return skip(&format!("the OS refused to run login: {e}"));
        }
        Err(e) => panic!("cannot start login: {e}"),
    };
    let pid = login_proc.id() as i32;
    let deadline = std::time::Instant::now() + LOGIN_WAIT;
    let rows = loop {
        let rows = imp::rows(std::process::id()).unwrap();
        let session_moved = rows.iter().find(|r| r.pid == pid).is_some_and(|me| {
            me.ident.is_some_and(|m| {
                rows.iter().any(|r| {
                    r.ident.is_some_and(|c| c.parent == m.id)
                        && matches!(&r.probe, Probe::Cwd(p) if p == std::path::Path::new("/"))
                })
            })
        });
        if session_moved {
            break rows;
        }
        if let Some(status) = login_proc.try_wait().unwrap() {
            let mut err = String::new();
            let _ = std::io::Read::read_to_string(login_proc.stderr.as_mut().unwrap(), &mut err);
            panic!("login exited before its session was seen: {status}: {err}");
        }
        if std::time::Instant::now() > deadline {
            let _ = login_proc.kill();
            let _ = login_proc.wait();
            panic!("login's session did not show up within {LOGIN_WAIT:?}");
        }
        std::thread::sleep(LOGIN_POLL);
    };
    let _ = login_proc.kill();
    let _ = login_proc.wait();
    let me = rows.iter().find(|r| r.pid == pid).unwrap();
    assert_eq!(me.probe, Probe::Wrapper, "login past authentication");
    // Judge the track on login and those of its children whose identity we
    // could read, the only ones we can tie to it: any other process on this
    // machine that refuses inspection would make the whole scan incomplete
    // and shield every track, hiding what this test pins. A child whose
    // identity read failed is left out, so "complete" covers this subset,
    // not every process login started.
    let login_id = me.ident.expect("login's identity held").id;
    let session = rows
        .iter()
        .filter(|r| r.pid == pid || r.ident.is_some_and(|i| i.parent == login_id))
        .map(|r| r.probe.clone());
    let scan = super::super::occupied::classify(session, false);
    assert!(
        scan.complete,
        "login and its identified children leave the scan complete"
    );
    assert!(
        !super::super::occupied::shields(track.path(), &scan),
        "the accepted exception: login's own directory does not shield"
    );
}

/// One scripted observation of a pid: identity before, probe, identity after.
type Attempt = (io::Result<imp::Ident>, Probe, io::Result<imp::Ident>);

fn esrch() -> io::Error {
    io::Error::from_raw_os_error(libc::ESRCH)
}

fn ok(id: u64) -> io::Result<imp::Ident> {
    Ok(imp::Ident { id, parent: 1 })
}

/// Run `observe` over a script; also returns how many attempts it used.
fn observe(script: Vec<Attempt>) -> (Option<imp::Ident>, Probe, usize) {
    let mut script = script.into_iter();
    let mut used = 0;
    let (ident, probe, _) = imp::observe(|| {
        used += 1;
        let (before, probe, after) = script.next().expect("observe asked past the script");
        (before, (probe, None), after)
    });
    (ident, probe, used)
}

/// Review on #2728: a pid reused between the identity reads means the
/// probe may describe another process, whose verdict is never trusted. A
/// skip verdict in particular (the refusal was judged on the newcomer's
/// owner or task info) must not let the original's track go.
#[test]
fn reused_pid_verdict_is_not_trusted() {
    for skip in [Probe::Foreign, Probe::Hidden, Probe::Gone, Probe::Opaque] {
        let script: Vec<Attempt> = (0..imp::OBSERVE_ATTEMPTS)
            .map(|n| (ok(10 + n as u64), skip.clone(), ok(11 + n as u64)))
            .collect();
        let (ident, probe, used) = observe(script);
        assert_eq!((ident, probe), (None, Probe::Failed), "{skip:?}");
        assert_eq!(used, imp::OBSERVE_ATTEMPTS);
    }
}

/// The swap is retried: once the pid holds still, the newcomer's own
/// verdict stands, so a rare exit does not block prune.
#[test]
fn reused_pid_is_observed_again() {
    let track = Probe::Cwd("/t".into());
    let (ident, probe, used) = observe(vec![
        (ok(10), Probe::Foreign, ok(11)),
        (ok(11), track.clone(), ok(11)),
    ]);
    assert_eq!((ident, probe, used), (ok(11).ok(), track, 2));
}

/// Something appeared at a pid that was empty when we looked: observe it.
#[test]
fn newcomer_at_an_empty_pid_is_observed_again() {
    let (ident, probe, used) = observe(vec![
        (Err(esrch()), Probe::Gone, ok(11)),
        (ok(11), Probe::Hidden, ok(11)),
    ]);
    assert_eq!((ident, probe, used), (ok(11).ok(), Probe::Hidden, 2));
}

/// A process that exits mid-probe leaves nothing at its pid: it is gone,
/// whatever the probe said, and the scan stays complete. A directory it
/// was seen in still shields; that only keeps more.
#[test]
fn exit_during_the_probe_is_gone() {
    for p in [Probe::Foreign, Probe::Hidden, Probe::Opaque, Probe::Gone] {
        let (ident, probe, used) = observe(vec![(ok(10), p, Err(esrch()))]);
        assert_eq!((ident, probe, used), (None, Probe::Gone, 1));
    }
    let (_, probe, _) = observe(vec![(ok(10), Probe::Cwd("/t".into()), Err(esrch()))]);
    assert_eq!(probe, Probe::Cwd("/t".into()));
    let (_, probe, _) = observe(vec![(Err(esrch()), Probe::Gone, Err(esrch()))]);
    assert_eq!(probe, Probe::Gone);
}

/// An identity read failing for any other reason proves nothing (review
/// round 2 on #2728): the pid may now hold an unseen newcomer, which a
/// directory seen for whatever was there before does not account for. Any
/// verdict but a block becomes a failure; a block stands.
#[test]
fn unreadable_identity_fails_closed() {
    let odd = || io::Error::from_raw_os_error(libc::EINVAL);
    let cwd = || Probe::Cwd("/outside".into());
    for p in [cwd(), Probe::Hidden, Probe::Foreign, Probe::Gone] {
        for (before, after) in [
            (Err(odd()), ok(10)),
            (ok(10), Err(odd())),
            (Err(odd()), Err(odd())),
        ] {
            let (ident, probe, used) = observe(vec![(before, p.clone(), after)]);
            assert_eq!((ident, probe, used), (None, Probe::Failed, 1), "{p:?}");
        }
    }
    let (_, probe, _) = observe(vec![(Err(odd()), Probe::Opaque, ok(10))]);
    assert_eq!(probe, Probe::Opaque);
}

/// The kernel never hands a live process unique id 0 (pid 0, the kernel
/// task, is the one that reads as 0, and is never probed); a 0 is refused
/// so no orphan can pass as a child of it.
#[test]
fn ident_refuses_id_zero() {
    let err = imp::ident(0).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    let pid1 = imp::ident(1).unwrap();
    assert_ne!(pid1.id, 0);
    assert!(!imp::has_inspected_child(
        imp::Ident { id: 0, parent: 0 },
        &[row(7, Some(pid1), Probe::Cwd("/x".into()))]
    ));
}

/// The vouch id is the row's unique id only while `read` still gives it,
/// driven with scripted reads so the race and the failure are both hit
/// (review on #2727).
#[test]
fn vouch_id_binds_only_to_a_stable_identity() {
    let seen = imp::Ident { id: 10, parent: 1 };
    let r = row(7, Some(seen), Probe::Opaque);
    assert_eq!(imp::vouchable_id(&r, |_| Ok(seen)), Some(10));
    // The pid changed hands after the probe: another process now.
    let newcomer = imp::Ident { id: 11, parent: 1 };
    assert_eq!(imp::vouchable_id(&r, |_| Ok(newcomer)), None);
    // It exited, or the read failed: no identity, never `None == None`.
    assert_eq!(imp::vouchable_id(&r, |_| Err(esrch())), None);
    // The row's own id did not hold across the probe: nothing to bind.
    let unstable = row(7, None, Probe::Opaque);
    assert_eq!(imp::vouchable_id(&unstable, |_| Ok(seen)), None);
}

/// The live reads a token is made of answer for this very process, and
/// twice the same: what a vouch compares between the report and a rerun.
#[test]
fn our_own_identity_and_boot_are_readable_and_stable() {
    let me = std::process::id() as libc::pid_t;
    let first = imp::ident(me).expect("our own unique id");
    assert_eq!(imp::ident(me).unwrap(), first);
    let r = row(me, Some(first), Probe::Opaque);
    assert_eq!(imp::vouchable_id(&r, imp::ident), Some(first.id));
    let boot = imp::boot_session().expect("kern.bootsessionuuid");
    assert_eq!(imp::boot_session().as_deref(), Some(boot.as_str()));
}
