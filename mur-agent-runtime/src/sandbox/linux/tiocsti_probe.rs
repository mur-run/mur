//! D4 (spec 2026-12-06) on a real kernel: the seccomp filter every agent
//! gets refuses `TIOCSTI` and `TIOCLINUX`, including a `cmd` with high bits
//! set (the kernel truncates `cmd` to 32 bits, so that spelling still means
//! TIOCSTI). An ordinary tty ioctl must keep working.
//!
//! The target is the slave side of a fresh `openpty`, so the test needs no
//! controlling terminal. The filter is irreversible, so it is installed in a
//! child re-exec of this test binary (same shape as `strict_exec_probe`).

use super::apply_seccomp_denylist;
use std::process::Command;

const CHILD_ENV: &str = "MUR_SECCOMP_TIOCSTI_PROBE";

const EXIT_OK: i32 = 0;
const EXIT_SETUP_FAILED: i32 = 21;
const EXIT_TIOCSTI_ALLOWED: i32 = 22;
const EXIT_HIGH_BITS_ALLOWED: i32 = 23;
const EXIT_TIOCLINUX_ALLOWED: i32 = 24;
const EXIT_CONTROL_DENIED: i32 = 25;
const EXIT_CONTROL_PRE_FAILED: i32 = 26;

/// Bit pattern above the 32 bits the kernel reads from `cmd`.
const HIGH_BITS: u64 = 1 << 32;

/// `ioctl` straight through `syscall`, so the full 64-bit `cmd` reaches the
/// kernel unchanged (libc's wrapper may narrow it).
fn raw_ioctl(fd: libc::c_int, cmd: u64, arg: *const libc::c_char) -> (libc::c_long, i32) {
    // SAFETY: ioctl on an fd we own; `arg` points at a live byte.
    let rc = unsafe { libc::syscall(libc::SYS_ioctl, fd, cmd, arg) };
    let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    (rc, errno)
}

fn refused(r: (libc::c_long, i32)) -> bool {
    r.0 == -1 && r.1 == libc::EPERM
}

fn child() -> ! {
    let (mut master, mut slave) = (0, 0);
    // SAFETY: out-pointers to two locals; NULL name/termios/winsize.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if rc != 0 {
        std::process::exit(EXIT_SETUP_FAILED);
    }
    let byte = b"x".as_ptr().cast::<libc::c_char>();
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let winsz = (&mut ws as *mut libc::winsize).cast::<libc::c_char>();

    // Control before the filter: an ordinary tty ioctl works on this fd.
    if raw_ioctl(slave, libc::TIOCGWINSZ as u64, winsz).0 != 0 {
        std::process::exit(EXIT_CONTROL_PRE_FAILED);
    }
    if apply_seccomp_denylist().is_err() {
        std::process::exit(EXIT_SETUP_FAILED);
    }
    if !refused(raw_ioctl(slave, libc::TIOCSTI as u64, byte)) {
        std::process::exit(EXIT_TIOCSTI_ALLOWED);
    }
    if !refused(raw_ioctl(slave, libc::TIOCSTI as u64 | HIGH_BITS, byte)) {
        std::process::exit(EXIT_HIGH_BITS_ALLOWED);
    }
    if !refused(raw_ioctl(slave, libc::TIOCLINUX as u64, byte)) {
        std::process::exit(EXIT_TIOCLINUX_ALLOWED);
    }
    if raw_ioctl(slave, libc::TIOCGWINSZ as u64, winsz).0 != 0 {
        std::process::exit(EXIT_CONTROL_DENIED);
    }
    let _ = master;
    std::process::exit(EXIT_OK);
}

#[test]
fn seccomp_refuses_tty_input_injection() {
    if std::env::var_os(CHILD_ENV).is_some() {
        child();
    }
    let name = concat!(module_path!(), "::seccomp_refuses_tty_input_injection");
    let name = name.split_once("::").map_or(name, |(_, rest)| rest);
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, "1")
        .output()
        .unwrap();
    let code = out.status.code();
    eprintln!(
        "child exit={code:?}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let why = match code {
        Some(EXIT_OK) => return,
        Some(EXIT_SETUP_FAILED) => "openpty or seccomp setup failed",
        Some(EXIT_CONTROL_PRE_FAILED) => "TIOCGWINSZ failed before the filter",
        Some(EXIT_TIOCSTI_ALLOWED) => "TIOCSTI was not refused",
        Some(EXIT_HIGH_BITS_ALLOWED) => "TIOCSTI with high cmd bits was not refused",
        Some(EXIT_TIOCLINUX_ALLOWED) => "TIOCLINUX was not refused",
        Some(EXIT_CONTROL_DENIED) => "filter broke an ordinary tty ioctl",
        _ => "child exited unexpectedly",
    };
    panic!("{why}");
}
