//! Is a person at this terminal?
//!
//! MUR treats "stdin and stderr are terminals" as the signal that someone can
//! answer a consent prompt. That signal is forgeable: any process that can
//! allocate a pseudo-terminal (`script`, `tmux`, `expect`) gets a tty on both
//! ends and can type its own "yes". A MUR agent is exactly such a process
//! once it holds a PTY, so a tty check alone would hand it a self-approval
//! path for permission widening.
//!
//! [`human_terminal`] adds the missing half: the process must also be outside
//! every MUR agent sandbox. That fact comes from the kernel, never from an
//! environment variable — an agent sets its own environment, which is the
//! same reason `mur-core`'s consent gate has no env override.
//!
//! Use this for every gate that asks a person to approve something. Display
//! decisions (colors, spinners, pagers) keep using `is_terminal()`.

use std::io::IsTerminal;

/// True only when a person can be at this terminal: stdin and stderr are
/// ttys AND this process is not inside a sandbox.
///
/// Fail-closed: a person running `mur` inside some other sandbox (an app
/// sandbox on macOS, a seccomp-filtered container on Linux) also gets
/// `false` and must pass `--yes`. Losing a prompt is the safe direction.
pub fn human_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal() && !sandboxed()
}

/// [`human_terminal`] for gates that read stdin but have always checked only
/// stdin (their prompt is not on stderr). Same sandbox rule.
pub fn human_stdin() -> bool {
    std::io::stdin().is_terminal() && !sandboxed()
}

/// True when the kernel reports this process as confined.
///
/// - macOS: `sandbox_check(getpid(), NULL, 0)` is non-zero under any
///   Seatbelt profile. Every sealed MUR agent and its children carry one.
/// - Linux: `Seccomp:` in `/proc/self/status` is `2` (filter mode). Every
///   sealed MUR agent installs a filter, and children inherit it, so a `mur`
///   started through tmux inside an agent still reports sealed. An
///   unreadable status file counts as sandboxed.
/// - Elsewhere: `false`; MUR has no agent sandbox there to detect.
pub fn sandboxed() -> bool {
    imp::sandboxed()
}

#[cfg(target_os = "macos")]
mod imp {
    pub(super) fn sandboxed() -> bool {
        // SAFETY: plain libSystem call; a NULL operation with no filter
        // arguments only asks whether a profile is attached.
        unsafe { pid_sealed(libc::getpid()) }
    }

    /// `pid` runs under a Seatbelt profile.
    ///
    /// # Safety
    /// Calls into libSystem; any pid value is accepted.
    pub(super) unsafe fn pid_sealed(pid: libc::pid_t) -> bool {
        unsafe { sandbox_check(pid, std::ptr::null(), 0) != 0 }
    }

    unsafe extern "C" {
        fn sandbox_check(
            pid: libc::pid_t,
            operation: *const libc::c_char,
            filter_type: libc::c_int,
            ...
        ) -> libc::c_int;
    }
}

#[cfg(target_os = "linux")]
mod imp {
    /// `/proc/self/status` value for `SECCOMP_MODE_FILTER`.
    const SECCOMP_MODE_FILTER: &str = "2";

    pub(super) fn sandboxed() -> bool {
        match std::fs::read_to_string("/proc/self/status") {
            Ok(status) => seccomp_filtered(&status),
            Err(_) => true,
        }
    }

    pub(super) fn seccomp_filtered(status: &str) -> bool {
        status
            .lines()
            .find_map(|l| l.strip_prefix("Seccomp:"))
            .is_some_and(|v| v.trim() == SECCOMP_MODE_FILTER)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod imp {
    pub(super) fn sandboxed() -> bool {
        false
    }
}

/// Whether `pid` runs under a Seatbelt profile (macOS only). Exposed so the
/// agent runtime asks the kernel through the same FFI as the consent gates.
#[cfg(target_os = "macos")]
pub fn pid_sealed(pid: libc::pid_t) -> bool {
    // SAFETY: see `imp::pid_sealed`.
    unsafe { imp::pid_sealed(pid) }
}

#[cfg(test)]
#[path = "presence_tests.rs"]
mod tests;
