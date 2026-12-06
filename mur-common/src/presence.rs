//! Is a person at this terminal? The one question every consent gate asks.
//!
//! `stdin().is_terminal()` alone is not the answer: a MUR agent that can open
//! a pseudo-terminal (`script`, `tmux`, a PTY broker) gets a real tty on
//! stdin and stderr, with nobody behind it. A gate that trusted the tty would
//! let the agent type "y" into its own permission prompt.
//!
//! So [`human_terminal`] also asks the kernel whether this process runs inside
//! a MUR agent sandbox. It never consults an environment variable: an agent
//! sets its own environment, which is the same reason `consent.rs` has no env
//! override (spec 2026-12-06 D3).
//!
//! Display-only decisions (colors, pagers, spinners) keep using
//! `is_terminal()` directly. Only gates — "may I ask a person?" — use this.

use std::io::IsTerminal;

/// True only when a person can be at this terminal: stdin and stderr are ttys
/// AND this process is not inside a MUR agent sandbox.
pub fn human_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal() && !process_sealed()
}

/// [`human_terminal`] for gates that read stdin and talk on stdout, the shape
/// several older prompts already had. Same kernel check, different second fd.
pub fn human_terminal_stdout() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal() && !process_sealed()
}

/// [`human_terminal`] for gates that only ever looked at stdin. Kept separate
/// so migrating such a gate does not also tighten it to require stderr.
pub fn human_stdin() -> bool {
    std::io::stdin().is_terminal() && !process_sealed()
}

/// True when the kernel reports this process is confined by a sandbox of the
/// kind every sealed MUR agent carries. Children inherit it, so a `mur`
/// started from an agent's bash — directly or through `script`/`tmux` —
/// reports sealed too.
///
/// - macOS: `sandbox_check(getpid(), NULL, 0) != 0` — any seatbelt profile.
/// - Linux: `/proc/self/status` `Seccomp:` is `2` (filter mode), which every
///   sealed agent has from the runtime's seccomp denylist.
/// - Elsewhere: `false`; there is no MUR agent sandbox to detect.
///
/// Fail-closed where it matters: on Linux an unreadable `/proc/self/status`
/// counts as sealed, so a gate refuses rather than asks.
pub fn process_sealed() -> bool {
    imp::process_sealed()
}

#[cfg(target_os = "macos")]
mod imp {
    pub(super) fn process_sealed() -> bool {
        // SAFETY: getpid has no preconditions.
        pid_sealed(unsafe { libc::getpid() })
    }

    /// `sandbox_check(pid, NULL, 0)` returns non-zero when `pid` runs under
    /// any sandbox profile.
    pub(crate) fn pid_sealed(pid: libc::pid_t) -> bool {
        // SAFETY: plain libSystem call; a NULL operation with no filter
        // arguments only queries whether a profile is attached.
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
    /// `Seccomp:` value for filter mode (`SECCOMP_MODE_FILTER`).
    const SECCOMP_MODE_FILTER: &str = "2";
    const STATUS_PATH: &str = "/proc/self/status";

    pub(super) fn process_sealed() -> bool {
        match std::fs::read_to_string(STATUS_PATH) {
            Ok(status) => seccomp_filtered(&status),
            Err(_) => true,
        }
    }

    pub(crate) fn seccomp_filtered(status: &str) -> bool {
        status
            .lines()
            .find_map(|l| l.strip_prefix("Seccomp:"))
            .is_some_and(|v| v.trim() == SECCOMP_MODE_FILTER)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod imp {
    pub(super) fn process_sealed() -> bool {
        false
    }
}

/// Kernel query for another pid. macOS only; the runtime's tests use it to
/// pin that launchd (pid 1) is not reported sealed.
#[cfg(target_os = "macos")]
pub fn pid_sealed(pid: libc::pid_t) -> bool {
    imp::pid_sealed(pid)
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    #[test]
    fn launchd_is_not_sealed() {
        assert!(!super::pid_sealed(1));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn seccomp_line_parsing() {
        use super::imp::seccomp_filtered;
        assert!(seccomp_filtered(
            "Name:\tx\nSeccomp:\t2\nSeccomp_filters:\t1\n"
        ));
        assert!(!seccomp_filtered("Name:\tx\nSeccomp:\t0\n"));
        // Strict mode (1) is not what MUR installs; do not count it.
        assert!(!seccomp_filtered("Seccomp:\t1\n"));
        // `Seccomp_filters:` must not be mistaken for `Seccomp:`.
        assert!(!seccomp_filtered("Seccomp_filters:\t2\n"));
        assert!(!seccomp_filtered(""));
    }

    #[test]
    fn human_terminal_implies_its_parts() {
        use std::io::IsTerminal;
        if super::human_terminal() {
            assert!(std::io::stdin().is_terminal());
            assert!(!super::process_sealed());
        }
    }
}
