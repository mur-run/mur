//! Spec 2026-12-06 D2 (macOS): `processes.pty` lets an agent allocate its
//! own PTYs, and still not reach a terminal it did not open.

use super::*;
use std::process::Command;

fn profile(pty: bool) -> String {
    build_sbpl_profile(&SandboxPolicy {
        pty,
        ..SandboxPolicy::default()
    })
}

fn tty_deny() -> String {
    format!("(deny file-read* (regex #\"{USER_TTY_REGEX}\"))")
}

#[test]
fn default_profile_has_no_pty_rules() {
    let p = profile(false);
    assert!(!p.contains("pseudo-tty"), "pseudo-tty in default:\n{p}");
    assert!(!p.contains("/dev/ptmx"), "/dev/ptmx in default:\n{p}");
    assert!(!p.contains(PTY_EXTENSION), "extension in default:\n{p}");
}

#[test]
fn pty_profile_has_rules_and_keeps_the_tty_deny() {
    let p = profile(true);
    for rule in pty_allow_rules() {
        assert!(p.contains(&rule), "missing {rule} in:\n{p}");
    }
    assert!(p.contains(&tty_deny()), "D4 deny dropped under pty:\n{p}");
}

/// The slave grant is scoped by the extension, never a bare regex (Task 0
/// row P2: a bare `ttys` grant opens the user's terminal for writing).
#[test]
fn slave_grant_always_requires_the_extension() {
    let p = profile(true);
    for line in p
        .lines()
        .filter(|l| l.contains("(allow") && l.contains("ttys"))
    {
        assert!(
            line.contains(&format!("(extension \"{PTY_EXTENSION}\")")),
            "unscoped slave grant: {line}"
        );
    }
}

/// Last-match-wins: the PTY allows must follow both the `/` write deny and
/// the D4 read deny. Before the D4 deny, that deny would also refuse the
/// agent's own slave and `openpty` would fail with EPERM. The extension in
/// the slave grant is what keeps the user's ttys denied.
#[test]
fn pty_rules_follow_write_baseline_and_tty_deny() {
    let p = profile(true);
    let lines: Vec<&str> = p.lines().collect();
    let pos = |needle: &str| lines.iter().position(|l| *l == needle).unwrap();
    let baseline = pos("(deny file-write* (subpath \"/\"))");
    let deny = pos(&tty_deny());
    for rule in pty_allow_rules() {
        let at = pos(&rule);
        assert!(
            baseline < at && deny < at,
            "{rule} at {at}, want after {baseline} and {deny}"
        );
    }
}

/// A user `fs_deny` on a PTY device still wins under `pty`: the allows land
/// after the `fs_deny` block, so it is re-asserted after them.
#[test]
fn user_fs_deny_on_ptmx_beats_the_pty_allows() {
    let p = build_sbpl_profile(&SandboxPolicy {
        pty: true,
        fs_deny: vec![PathBuf::from("/dev/ptmx"), PathBuf::from("/Users/x/secret")],
        ..SandboxPolicy::default()
    });
    let lines: Vec<&str> = p.lines().collect();
    let last = |needle: &str| lines.iter().rposition(|l| *l == needle).unwrap();
    let allows = pty_allow_rules().map(|r| last(&r));
    for deny in [
        "(deny file-read* (subpath \"/dev/ptmx\"))",
        "(deny file-write* (subpath \"/dev/ptmx\"))",
    ] {
        let at = last(deny);
        assert!(
            allows.iter().all(|a| *a < at),
            "{deny} at {at} is overridden by a PTY allow at {allows:?}"
        );
    }
    // A deny outside /dev is not re-emitted after the PTY block.
    let secret = last("(deny file-read* (subpath \"/Users/x/secret\"))");
    assert!(
        allows.iter().all(|a| *a > secret),
        "non-/dev deny re-emitted"
    );
}

// --- Sealed end to end: re-exec this test binary, seal, then probe. ---

const CHILD_ENV: &str = "MUR_D2_PTY_PROBE";
/// Non-zero on purpose: a `--exact` filter that matches nothing exits 0.
const EXIT_OK: i32 = 40;
const EXIT_SEAL_FAILED: i32 = 41;
const EXIT_OPENPTY_FAILED: i32 = 42;
const EXIT_OPENPTY_SUCCEEDED: i32 = 43;
const EXIT_OWN_SLAVE_BROKEN: i32 = 44;
const EXIT_FOREIGN_READ_OPEN: i32 = 45;
const EXIT_FOREIGN_WRITE_OPEN: i32 = 46;
const EXIT_SCRIPT_FAILED: i32 = 47;
/// A refusal that was not the sandbox's EPERM proves nothing about the seal.
const EXIT_WRONG_ERROR: i32 = 48;

/// The seal refuses with EPERM; any other error (ENOENT, EBADF…) would let a
/// broken probe pass as a refusal.
fn sandbox_denied(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::PermissionDenied
}

/// Each probe is `<mode>` or `<mode>:<foreign tty path>`. `denyptmx` grants
/// `pty` but has a user `fs_deny` on `/dev/ptmx`, which must win.
fn child(spec: &str) -> ! {
    let (mode, foreign) = spec.split_once(':').unwrap_or((spec, ""));
    let fs_deny = if mode == "denyptmx" {
        vec![PathBuf::from("/dev/ptmx")]
    } else {
        Vec::new()
    };
    let sbpl = build_sbpl_profile(&SandboxPolicy {
        pty: mode != "nopty",
        fs_deny,
        ..SandboxPolicy::default()
    });
    if let Err(e) = init_profile(&sbpl) {
        eprintln!("probe: seal failed: {e}");
        std::process::exit(EXIT_SEAL_FAILED);
    }
    let want_pty = !matches!(mode, "nopty" | "denyptmx");
    let own = try_openpty();
    match (want_pty, own) {
        (false, Ok(_)) => std::process::exit(EXIT_OPENPTY_SUCCEEDED),
        (false, Err(e)) if sandbox_denied(&e) => {
            eprintln!("probe: openpty refused in mode {mode}: {e}");
            std::process::exit(EXIT_OK);
        }
        (false, Err(e)) => {
            eprintln!("probe: openpty failed, but not with EPERM: {e}");
            std::process::exit(EXIT_WRONG_ERROR);
        }
        (true, Err(e)) => {
            eprintln!("probe: openpty failed: {e}");
            std::process::exit(EXIT_OPENPTY_FAILED);
        }
        (true, Ok(own)) => {
            // The slave we allocated must open by path, read and write.
            let rw = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&own.path);
            if let Err(e) = rw {
                eprintln!("probe: own slave {} refused: {e}", own.path.display());
                std::process::exit(EXIT_OWN_SLAVE_BROKEN);
            }
        }
    }
    if mode == "script" {
        let st = Command::new("/usr/bin/script")
            .args(["-q", "/dev/null", "/usr/bin/true"])
            .status();
        if !matches!(st, Ok(s) if s.success()) {
            eprintln!("probe: script(1) failed: {st:?}");
            std::process::exit(EXIT_SCRIPT_FAILED);
        }
    }
    if !foreign.is_empty() {
        let opens = [
            (std::fs::File::open(foreign), EXIT_FOREIGN_READ_OPEN),
            (
                std::fs::OpenOptions::new().write(true).open(foreign),
                EXIT_FOREIGN_WRITE_OPEN,
            ),
        ];
        for (open, opened) in opens {
            match open {
                Ok(_) => std::process::exit(opened),
                Err(e) if sandbox_denied(&e) => {}
                Err(e) => {
                    eprintln!("probe: foreign {foreign} failed, but not with EPERM: {e}");
                    std::process::exit(EXIT_WRONG_ERROR);
                }
            }
        }
    }
    std::process::exit(EXIT_OK);
}

struct Pty {
    master: libc::c_int,
    slave: libc::c_int,
    path: PathBuf,
}

impl Drop for Pty {
    fn drop(&mut self) {
        // SAFETY: closing fds this struct owns.
        unsafe {
            libc::close(self.slave);
            libc::close(self.master);
        }
    }
}

fn try_openpty() -> std::io::Result<Pty> {
    let (mut master, mut slave) = (0, 0);
    // SAFETY: openpty writes two fds; NULL name/termios/winsize are allowed.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `slave` is an open tty fd; the static buffer is copied at once.
    let name = unsafe { libc::ttyname(slave) };
    let path = if name.is_null() {
        PathBuf::new()
    } else {
        PathBuf::from(
            unsafe { std::ffi::CStr::from_ptr(name) }
                .to_string_lossy()
                .into_owned(),
        )
    };
    Ok(Pty {
        master,
        slave,
        path,
    })
}

/// `true` = skip: the test process is already sealed and macOS refuses a
/// nested `sandbox_init` (#1697). Under `CI` that would hide a regression in
/// the PTY rules behind a green run, so it panics there instead.
fn sealed_skip() -> bool {
    if !current_process_sealed() {
        return false;
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "test process is already sealed under CI, so the PTY seal tests cannot run (#1697)"
    );
    eprintln!("skip: already sealed; macOS refuses a nested sandbox_init (#1697)");
    true
}

/// Runs `test` in a sealed child with `spec`; `None` when the test process
/// is itself sealed (macOS refuses a nested `sandbox_init`, #1697).
fn run_child(test: &str, spec: &str) -> Option<(Option<i32>, String)> {
    if sealed_skip() {
        return None;
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, spec)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    eprintln!("child exit={:?}\n{err}", out.status.code());
    Some((out.status.code(), err))
}

fn test_name(full: &str) -> &str {
    full.split_once("::").map_or(full, |(_, rest)| rest)
}

#[test]
fn sealed_without_pty_cannot_allocate_one() {
    if let Some(spec) = std::env::var_os(CHILD_ENV) {
        child(&spec.to_string_lossy());
    }
    let name = test_name(concat!(
        module_path!(),
        "::sealed_without_pty_cannot_allocate_one"
    ));
    if let Some((code, _)) = run_child(name, "nopty") {
        assert_eq!(code, Some(EXIT_OK), "want openpty refused without pty");
    }
}

/// The kernel, not just the rule order, honours a user `fs_deny` on
/// `/dev/ptmx` under `pty`. The control is the `script` test below: the same
/// policy without the deny allocates a PTY.
#[test]
fn sealed_with_pty_honours_a_user_deny_on_ptmx() {
    if let Some(spec) = std::env::var_os(CHILD_ENV) {
        child(&spec.to_string_lossy());
    }
    let name = test_name(concat!(
        module_path!(),
        "::sealed_with_pty_honours_a_user_deny_on_ptmx"
    ));
    if let Some((code, _)) = run_child(name, "denyptmx") {
        assert_eq!(code, Some(EXIT_OK), "fs_deny on /dev/ptmx did not win");
    }
}

#[test]
fn sealed_with_pty_owns_its_ptys_and_runs_script() {
    if let Some(spec) = std::env::var_os(CHILD_ENV) {
        child(&spec.to_string_lossy());
    }
    let name = test_name(concat!(
        module_path!(),
        "::sealed_with_pty_owns_its_ptys_and_runs_script"
    ));
    if let Some((code, _)) = run_child(name, "script") {
        assert_eq!(code, Some(EXIT_OK), "pty grant did not work end to end");
    }
}

/// Task 0 row P3 on the real launch path: a tty the agent did not allocate
/// stays closed for read and write, even with `pty`.
#[test]
fn sealed_with_pty_cannot_open_a_foreign_tty() {
    if let Some(spec) = std::env::var_os(CHILD_ENV) {
        child(&spec.to_string_lossy());
    }
    if sealed_skip() {
        return;
    }
    let foreign = try_openpty().expect("unsealed openpty");
    std::fs::File::open(&foreign.path).expect("control: unsealed open of our own pty");
    let name = test_name(concat!(
        module_path!(),
        "::sealed_with_pty_cannot_open_a_foreign_tty"
    ));
    let spec = format!("pty:{}", foreign.path.display());
    if let Some((code, _)) = run_child(name, &spec) {
        assert_eq!(code, Some(EXIT_OK), "foreign tty reachable under pty");
    }
}
