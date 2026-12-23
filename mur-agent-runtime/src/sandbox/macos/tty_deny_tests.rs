//! Spec 2026-12-06 D4 (macOS): an agent cannot open the user's terminals.

use super::*;
use std::path::Path;
use std::process::Command;

fn default_profile() -> String {
    build_sbpl_profile(&SandboxPolicy::default())
}

#[test]
fn tty_read_deny_is_emitted_for_every_agent() {
    let profile = default_profile();
    let rule = format!("(deny file-read* (regex #\"{USER_TTY_REGEX}\"))");
    assert!(profile.contains(&rule), "missing D4 deny in:\n{profile}");
}

/// The aliases are denied for every agent, and no later allow names them.
#[test]
fn tty_alias_denies_hold_with_and_without_pty() {
    for pty in [false, true] {
        let profile = build_sbpl_profile(&SandboxPolicy {
            pty,
            fs_read: vec![PathBuf::from("/dev")],
            ..SandboxPolicy::default()
        });
        let lines: Vec<&str> = profile.lines().collect();
        for alias in USER_TTY_ALIASES {
            let rule = format!("(deny file-read* (literal \"{alias}\"))");
            let at = lines
                .iter()
                .rposition(|l| *l == rule)
                .unwrap_or_else(|| panic!("pty={pty}: missing {rule} in:\n{profile}"));
            let reopened = lines[at..].iter().any(|l| {
                l.contains("(allow file-read")
                    && (l.contains(&format!("\"{alias}\"")) || l.contains("(subpath \"/dev\")"))
            });
            assert!(!reopened, "pty={pty}: {alias} re-allowed in:\n{profile}");
        }
    }
}

/// SBPL is last-match-wins: no read allow may follow the deny, or it would
/// reopen the user's ttys.
#[test]
fn tty_read_deny_follows_every_read_allow() {
    let policy = SandboxPolicy {
        fs_read: vec![PathBuf::from("/dev"), PathBuf::from("/")],
        ..SandboxPolicy::default()
    };
    let profile = build_sbpl_profile(&policy);
    let lines: Vec<&str> = profile.lines().collect();
    let deny = lines
        .iter()
        .position(|l| l.contains(USER_TTY_REGEX))
        .expect("D4 deny present");
    let late_allow: Vec<&&str> = lines[deny..]
        .iter()
        .filter(|l| l.contains("(allow file-read"))
        .collect();
    assert!(
        late_allow.is_empty(),
        "read allow after D4 deny: {late_allow:?}"
    );
}

#[test]
fn regex_matches_user_ttys_only() {
    let re = regex::Regex::new(USER_TTY_REGEX).unwrap();
    for p in ["/dev/ttys000", "/dev/ttys1", "/dev/ttys042"] {
        assert!(re.is_match(p), "{p} must be denied");
    }
    for p in [
        "/dev/tty",
        "/dev/null",
        "/dev/ttysx",
        "/dev/ttys000/x",
        "/dev/ptmx",
    ] {
        assert!(!re.is_match(p), "{p} must not be caught");
    }
}

// --- Sealed end to end: re-exec this test binary, seal, try the open. ---
//
// The target is a pty this test opens itself (`/dev/ttysN` on macOS), so the
// probe runs on headless runners too, and the unsealed open below is the
// control: a refusal inside the child can only come from the profile.

const CHILD_ENV: &str = "MUR_D4_TTY_PROBE";
/// Non-zero on purpose: a `--exact` filter that matches nothing makes
/// libtest exit 0, and that must not read as a pass.
const EXIT_OPEN_DENIED: i32 = 35;
const EXIT_SEAL_FAILED: i32 = 30;
const EXIT_OPEN_SUCCEEDED: i32 = 31;
const EXIT_STDIO_BROKEN: i32 = 32;
const EXIT_WRONG_ERRNO: i32 = 33;
const EXIT_CONTROL_BROKEN: i32 = 34;
/// A readable non-tty device; the profile must still let the agent open it,
/// or the tty refusal could be a deny-everything profile.
const CONTROL_PATH: &str = "/dev/null";

fn child(tty: &Path) -> ! {
    if let Err(e) = init_profile(&default_profile()) {
        eprintln!("probe: seal failed: {e}");
        std::process::exit(EXIT_SEAL_FAILED);
    }
    // The agent's own inherited stdio must keep working after the deny.
    use std::io::Write;
    if writeln!(std::io::stderr(), "probe: sealed").is_err() {
        std::process::exit(EXIT_STDIO_BROKEN);
    }
    if let Err(e) = std::fs::File::open(CONTROL_PATH) {
        eprintln!("probe: control open {CONTROL_PATH} refused: {e}");
        std::process::exit(EXIT_CONTROL_BROKEN);
    }
    match std::fs::File::open(tty) {
        Ok(_) => std::process::exit(EXIT_OPEN_SUCCEEDED),
        // Seatbelt reports a profile denial as EPERM; anything else (ENOENT,
        // EACCES, EBUSY) is not evidence of the D4 rule.
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => {
            eprintln!("probe: open {} refused by profile: {e}", tty.display());
            std::process::exit(EXIT_OPEN_DENIED);
        }
        Err(e) => {
            eprintln!("probe: open {} failed with {e}, want EPERM", tty.display());
            std::process::exit(EXIT_WRONG_ERRNO);
        }
    }
}

/// A pty pair owned by this test. Both fds stay open (in the returned
/// guard) while the child runs, so the slave path stays valid.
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

fn open_pty() -> Pty {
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
    assert_eq!(rc, 0, "openpty: {}", std::io::Error::last_os_error());
    // SAFETY: `slave` is an open tty fd; ttyname returns a static buffer we
    // copy out immediately.
    let name = unsafe { libc::ttyname(slave) };
    assert!(
        !name.is_null(),
        "ttyname: {}",
        std::io::Error::last_os_error()
    );
    let path = PathBuf::from(
        unsafe { std::ffi::CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned(),
    );
    Pty {
        master,
        slave,
        path,
    }
}

#[test]
fn sealed_agent_cannot_read_a_user_tty() {
    if let Some(tty) = std::env::var_os(CHILD_ENV) {
        child(Path::new(&tty));
    }
    if current_process_sealed() {
        eprintln!("skip: already sealed; macOS refuses a nested sandbox_init (#1697)");
        return;
    }
    let pty = open_pty();
    let re = regex::Regex::new(USER_TTY_REGEX).unwrap();
    assert!(
        re.is_match(&pty.path.to_string_lossy()),
        "openpty gave {}, outside the D4 pattern",
        pty.path.display()
    );
    // Control: unsealed, this process can open it.
    std::fs::File::open(&pty.path).expect("unsealed open of our own pty");

    let name = concat!(module_path!(), "::sealed_agent_cannot_read_a_user_tty");
    let name = name.split_once("::").map_or(name, |(_, rest)| rest);
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, &pty.path)
        .output()
        .unwrap();
    let code = out.status.code();
    eprintln!(
        "child exit={code:?}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_ne!(
        code,
        Some(0),
        "child ran no test: the --exact filter matched nothing"
    );
    assert_ne!(code, Some(EXIT_SEAL_FAILED), "sandbox_init failed");
    assert_ne!(code, Some(EXIT_STDIO_BROKEN), "D4 broke inherited stdio");
    assert_ne!(
        code,
        Some(EXIT_CONTROL_BROKEN),
        "profile refused /dev/null too"
    );
    assert_ne!(
        code,
        Some(EXIT_WRONG_ERRNO),
        "refused, but not by the profile"
    );
    assert_eq!(
        code,
        Some(EXIT_OPEN_DENIED),
        "sealed agent opened {} for reading",
        pty.path.display()
    );
}

// --- Aliases (#3037): the child needs a controlling terminal of its own, or
// `/dev/tty` fails with ENXIO whether or not the profile denies it. ---

const ALIAS_CHILD_ENV: &str = "MUR_D4_TTY_ALIAS_PROBE";
const EXIT_NO_CTTY: i32 = 36;

fn open_alias(path: &str) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(path)
}

/// `spec` is `<pty|nopty>:<slave path>`.
fn alias_child(spec: &str) -> ! {
    use std::os::fd::AsRawFd;
    let (mode, slave) = spec.split_once(':').expect("mode:slave");
    // SAFETY: setsid has no memory preconditions.
    let sid = unsafe { libc::setsid() };
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(slave)
        .expect("unsealed open of the test's slave");
    // SAFETY: `tty` is an open fd and TIOCSCTTY takes an int.
    let rc = unsafe { libc::ioctl(tty.as_raw_fd(), libc::TIOCSCTTY as _, 0) };
    // Control: unsealed, `/dev/tty` opens. `/dev/console` belongs to whoever
    // is logged in, so it is only probed where this user could read it.
    if let Err(e) = open_alias("/dev/tty") {
        eprintln!("probe: no controlling tty (setsid={sid}, ioctl={rc}): {e}");
        std::process::exit(EXIT_NO_CTTY);
    }
    let probes: Vec<&str> = USER_TTY_ALIASES
        .into_iter()
        .filter(|p| open_alias(p).is_ok())
        .collect();
    eprintln!("probe: openable before the seal: {probes:?}");

    let profile = build_sbpl_profile(&SandboxPolicy {
        pty: mode == "pty",
        ..SandboxPolicy::default()
    });
    if let Err(e) = init_profile(&profile) {
        eprintln!("probe: seal failed: {e}");
        std::process::exit(EXIT_SEAL_FAILED);
    }
    if open_alias(CONTROL_PATH).is_err() {
        std::process::exit(EXIT_CONTROL_BROKEN);
    }
    // A terminal fd held from before the seal keeps working.
    // SAFETY: isatty only inspects the open fd.
    if unsafe { libc::isatty(tty.as_raw_fd()) } != 1 {
        std::process::exit(EXIT_STDIO_BROKEN);
    }
    for path in probes {
        match open_alias(path) {
            Ok(_) => {
                eprintln!("probe: sealed open of {path} succeeded");
                std::process::exit(EXIT_OPEN_SUCCEEDED);
            }
            Err(e) if e.raw_os_error() == Some(libc::EPERM) => {}
            Err(e) => {
                eprintln!("probe: open {path} failed with {e}, want EPERM");
                std::process::exit(EXIT_WRONG_ERRNO);
            }
        }
    }
    std::process::exit(EXIT_OPEN_DENIED);
}

#[test]
fn sealed_agent_cannot_read_its_controlling_tty_by_alias() {
    if let Some(spec) = std::env::var_os(ALIAS_CHILD_ENV) {
        alias_child(&spec.to_string_lossy());
    }
    if current_process_sealed() {
        assert!(
            std::env::var_os("CI").is_none(),
            "test process is already sealed under CI, so this cannot run (#1697)"
        );
        eprintln!("skip: already sealed; macOS refuses a nested sandbox_init (#1697)");
        return;
    }
    let name = concat!(
        module_path!(),
        "::sealed_agent_cannot_read_its_controlling_tty_by_alias"
    );
    let name = name.split_once("::").map_or(name, |(_, rest)| rest);
    for mode in ["nopty", "pty"] {
        let pty = open_pty();
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .env(ALIAS_CHILD_ENV, format!("{mode}:{}", pty.path.display()))
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        eprintln!("{mode}: child exit={:?}\n{err}", out.status.code());
        assert_eq!(
            out.status.code(),
            Some(EXIT_OPEN_DENIED),
            "{mode}: want every alias refused with EPERM:\n{err}"
        );
    }
}
