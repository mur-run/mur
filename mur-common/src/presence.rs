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
/// - Linux: sealed unless `/proc/self/status` positively reports `Seccomp: 0`
///   (no filter). Every sealed agent runs in filter mode (`2`) from the
///   runtime's seccomp denylist; an unreadable file, a missing or malformed
///   `Seccomp:` line, or any other value also counts as sealed.
/// - Elsewhere: `false`; there is no MUR agent sandbox to detect, so these
///   platforms keep the tty-only answer. This branch is NOT fail-closed.
///
/// Fail-closed on macOS and Linux: an answer the kernel did not give
/// explicitly counts as sealed, so a gate refuses rather than asks. The cost
/// is a false "nobody here" for a person whose shell already runs under some
/// other seccomp filter (e.g. a container's default profile); they pass the
/// gate's explicit flag (`--yes`) instead of answering a prompt.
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
    /// `Seccomp:` value for "no filter" (`SECCOMP_MODE_DISABLED`). The only
    /// value that proves this process is outside a sandbox.
    const SECCOMP_MODE_DISABLED: &str = "0";
    const STATUS_PATH: &str = "/proc/self/status";

    pub(super) fn process_sealed() -> bool {
        match std::fs::read_to_string(STATUS_PATH) {
            Ok(status) => status_sealed(&status),
            Err(_) => true,
        }
    }

    /// Sealed unless the first `Seccomp:` line says exactly `0`. Missing,
    /// malformed, strict (`1`), filter (`2`) and unknown values are all
    /// sealed: only positive evidence of no confinement permits a prompt.
    pub(crate) fn status_sealed(status: &str) -> bool {
        status
            .lines()
            .find_map(|l| l.strip_prefix("Seccomp:"))
            .is_none_or(|v| v.trim() != SECCOMP_MODE_DISABLED)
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
    fn seccomp_status_parsing() {
        use super::imp::status_sealed;
        // The one unsealed answer: an explicit `0`.
        assert!(!status_sealed(
            "Name:\tx\nSeccomp:\t0\nSeccomp_filters:\t0\n"
        ));
        // Filter mode, the shape of every sealed agent.
        assert!(status_sealed(
            "Name:\tx\nSeccomp:\t2\nSeccomp_filters:\t1\n"
        ));
        // Anything not positively `0` fails closed.
        for unknown in [
            "",
            "Name:\tx\n",
            "Seccomp:\t1\n",
            "Seccomp:\t\n",
            "Seccomp:\tzero\n",
            "Seccomp:\t00\n",
            "Seccomp:\t3\n",
            // `Seccomp_filters:` must not stand in for a missing `Seccomp:`.
            "Seccomp_filters:\t0\n",
        ] {
            assert!(status_sealed(unknown), "{unknown:?} must count as sealed");
        }
    }

    /// The live kernel agrees with the parser on this test process.
    #[cfg(target_os = "linux")]
    #[test]
    fn live_status_matches_parser() {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        assert_eq!(super::process_sealed(), super::imp::status_sealed(&status));
    }
}
