//! Spec 2026-12-06 D4 (Linux): a sealed agent cannot inject keystrokes into a
//! terminal through `TIOCSTI` or `TIOCLINUX`. Before 6.2 (and wherever
//! `dev.tty.legacy_tiocsti` is still 1) `TIOCSTI` is permitted on the
//! caller's controlling terminal, so an agent whose runtime was started in
//! the foreground of the user's shell could type into it. The seccomp
//! denylist refuses both commands outright.
//!
//! The commands the probe fires come from [`REQUIRED_DENIED`], written from
//! the kernel ABI here — not from the production list — so a mistake in
//! `TTY_INJECTION_IOCTLS` cannot also redefine what this test checks.
//!
//! The pty is opened BEFORE sealing — the shape of a tty fd an agent
//! inherits. `restrict_self` is irreversible, so the sealed half runs in a
//! child re-exec of this test binary (same shape as `unix_connect_probe`).

// `libc::Ioctl` and the `TIOC*` constants are `c_ulong` (= `u64` on 64-bit
// glibc) but `c_int` on musl; the `as u64` casts here are no-ops only on
// glibc, the same reason `TTY_INJECTION_IOCTLS` carries this allow.
#![allow(clippy::unnecessary_cast)]

use super::{TTY_INJECTION_IOCTLS, apply_linux};
use crate::sandbox::SandboxPolicy;
use std::process::Command;

const CHILD_ENV: &str = "MUR_D4_TIOCSTI_PROBE";

/// Non-zero on purpose: a `--exact` filter that matches nothing makes
/// libtest exit 0, and that must not read as a pass.
const EXIT_OK: i32 = 47;
const EXIT_SETUP_FAILED: i32 = 40;
const EXIT_INJECT_ALLOWED: i32 = 41;
const EXIT_HIGH_BITS_ALLOWED: i32 = 42;
const EXIT_WRONG_ERRNO: i32 = 43;
const EXIT_CONTROL_BROKEN: i32 = 44;
const EXIT_NO_PTY: i32 = 45;
/// Unsealed TIOCSTI already refused with EPERM (e.g. kernel >= 6.2 with
/// `legacy_tiocsti=0` reports EIO, but a missing controlling tty reports
/// EPERM). The sealed EPERM would then prove nothing about the filter.
const EXIT_INCONCLUSIVE: i32 = 46;

/// The spec, independent of production: `TIOCSTI` and `TIOCLINUX` from
/// `include/uapi/asm-generic/ioctls.h`, which both supported seccomp arches
/// (x86_64, aarch64) use unchanged.
const REQUIRED_DENIED: [(&str, u64); 2] = [("TIOCSTI", 0x5412), ("TIOCLINUX", 0x541C)];

/// Bits above the 32 the kernel reads; a 64-bit compare would miss them.
const HIGH_BITS: u64 = 0xdead_beef_0000_0000;

fn ioctl_errno(fd: i32, cmd: u64, arg: *mut libc::c_void) -> Option<i32> {
    // SAFETY: raw ioctl on an fd we own; `arg` points to a live buffer large
    // enough for every command used here.
    let rc = unsafe { libc::syscall(libc::SYS_ioctl, fd, cmd, arg) };
    (rc == -1).then(|| std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
}

fn child() -> ! {
    // A fresh pty pair, opened before the seal.
    let (mut master, mut slave) = (0, 0);
    // SAFETY: openpty writes two fds into the out-params; NULL name/termios/winsize.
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
        eprintln!("probe: openpty failed: {}", std::io::Error::last_os_error());
        std::process::exit(EXIT_NO_PTY);
    }
    // Control before the seal. Without a controlling tty the kernel itself
    // refuses TIOCSTI with EPERM (non-root), which would make the sealed
    // EPERM below indistinguishable from "no filter". So make the slave our
    // controlling terminal first, and require the unsealed call to not be
    // EPERM.
    // SAFETY: setsid/ioctl have no memory preconditions; TIOCSCTTY takes an int.
    unsafe {
        libc::setsid();
        libc::ioctl(slave, libc::TIOCSCTTY as _, 0);
    }
    let mut pre: u8 = b'\n';
    let pre_arg = (&mut pre as *mut u8).cast::<libc::c_void>();
    let unsealed = ioctl_errno(slave, libc::TIOCSTI as u64, pre_arg);
    eprintln!("probe: unsealed TIOCSTI errno {unsealed:?}");
    if unsealed == Some(libc::EPERM) {
        std::process::exit(EXIT_INCONCLUSIVE);
    }
    if let Err(e) = apply_linux(&SandboxPolicy::default()) {
        eprintln!("probe: apply_linux failed: {e:#}");
        std::process::exit(EXIT_SETUP_FAILED);
    }

    let mut byte: u8 = b'x';
    let arg = (&mut byte as *mut u8).cast::<libc::c_void>();
    for &(label, cmd) in &REQUIRED_DENIED {
        match ioctl_errno(slave, cmd, arg) {
            None => {
                eprintln!("probe: ioctl {label} ({cmd:#x}) SUCCEEDED");
                std::process::exit(EXIT_INJECT_ALLOWED);
            }
            Some(libc::EPERM) => {}
            Some(e) => {
                eprintln!("probe: ioctl {cmd:#x} errno {e}, want EPERM");
                std::process::exit(EXIT_WRONG_ERRNO);
            }
        }
        match ioctl_errno(slave, cmd | HIGH_BITS, arg) {
            None => {
                eprintln!("probe: ioctl {:#x} (high bits) SUCCEEDED", cmd | HIGH_BITS);
                std::process::exit(EXIT_HIGH_BITS_ALLOWED);
            }
            Some(libc::EPERM) => {}
            Some(e) => {
                eprintln!("probe: high-bit ioctl errno {e}, want EPERM");
                std::process::exit(EXIT_WRONG_ERRNO);
            }
        }
    }

    // Control: other tty ioctls still work, or the filter is too broad.
    // SAFETY: zeroed winsize is a valid out-buffer for TIOCGWINSZ.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let ws_arg = (&mut ws as *mut libc::winsize).cast::<libc::c_void>();
    if let Some(e) = ioctl_errno(master, libc::TIOCGWINSZ as u64, ws_arg) {
        eprintln!("probe: TIOCGWINSZ refused (errno {e}); filter too broad");
        std::process::exit(EXIT_CONTROL_BROKEN);
    }
    std::process::exit(EXIT_OK);
}

/// The production list names exactly the spec's commands, and libc agrees
/// with the ABI numbers above.
#[test]
fn production_list_matches_the_spec() {
    assert_eq!(libc::TIOCSTI as u64, REQUIRED_DENIED[0].1);
    assert_eq!(libc::TIOCLINUX as u64, REQUIRED_DENIED[1].1);
    let mut prod = TTY_INJECTION_IOCTLS.to_vec();
    let mut spec: Vec<u64> = REQUIRED_DENIED.iter().map(|&(_, c)| c).collect();
    prod.sort_unstable();
    spec.sort_unstable();
    assert_eq!(prod, spec);
}

#[test]
fn sealed_agent_cannot_inject_into_a_tty() {
    if std::env::var_os(CHILD_ENV).is_some() {
        child();
    }
    let name = concat!(module_path!(), "::sealed_agent_cannot_inject_into_a_tty");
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
    if code == Some(EXIT_NO_PTY) {
        eprintln!("skip: no pty available in this environment");
        return;
    }
    if code == Some(EXIT_INCONCLUSIVE) {
        eprintln!("skip: unsealed TIOCSTI is already EPERM here; cannot attribute the refusal");
        return;
    }
    assert_ne!(
        code,
        Some(0),
        "child ran no test: the --exact filter matched nothing"
    );
    assert_ne!(code, Some(EXIT_SETUP_FAILED), "sandbox setup failed");
    assert_ne!(code, Some(EXIT_INJECT_ALLOWED), "TIOCSTI/TIOCLINUX allowed");
    assert_ne!(
        code,
        Some(EXIT_HIGH_BITS_ALLOWED),
        "high-bit cmd bypassed the filter"
    );
    assert_ne!(
        code,
        Some(EXIT_CONTROL_BROKEN),
        "filter refused an unrelated ioctl"
    );
    assert_eq!(code, Some(EXIT_OK));
}
