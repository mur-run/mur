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
/// - Linux: sealed unless the calling thread's `/proc/thread-self/status`
///   reports exactly one `Seccomp: 0`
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
    const SECCOMP_KEY: &str = "Seccomp:";
    /// Seccomp mode is per thread, and `/proc/self/status` reports the
    /// thread-group leader, so the calling thread's own view is read.
    const THREAD_STATUS_PATH: &str = "/proc/thread-self/status";

    pub(super) fn process_sealed() -> bool {
        match read_thread_status() {
            Some(status) => status_sealed(&status),
            None => true,
        }
    }

    /// The calling thread's status. `/proc/thread-self` needs Linux 3.17;
    /// older kernels get the same file through `/proc/self/task/<tid>`.
    /// `None` when neither reads, which the caller treats as sealed.
    pub(crate) fn read_thread_status() -> Option<String> {
        std::fs::read_to_string(THREAD_STATUS_PATH)
            .or_else(|_| {
                // The raw syscall, not `libc::gettid()`: the wrapper needs
                // glibc 2.30, the syscall works on every kernel we support.
                // SAFETY: SYS_gettid takes no arguments and cannot fail.
                let tid = unsafe { libc::syscall(libc::SYS_gettid) };
                std::fs::read_to_string(format!("/proc/self/task/{tid}/status"))
            })
            .ok()
    }

    /// Sealed unless exactly one `Seccomp:` line says exactly `0`.
    /// Missing, duplicated, malformed, strict (`1`), filter (`2`) and
    /// unknown values are all sealed: only unambiguous evidence of no
    /// confinement permits a prompt.
    pub(crate) fn status_sealed(status: &str) -> bool {
        let mut values = status.lines().filter_map(|l| l.strip_prefix(SECCOMP_KEY));
        match (values.next(), values.next()) {
            (Some(v), None) => v.trim() != SECCOMP_MODE_DISABLED,
            _ => true,
        }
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
    // `pid_sealed(1)` is pinned once, by the runtime's sandbox tests.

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
            // Duplicate keys are ambiguous: any second line fails closed,
            // whichever order the values come in.
            "Seccomp:\t0\nSeccomp:\t2\n",
            "Seccomp:\t2\nSeccomp:\t0\n",
            "Seccomp:\t0\nSeccomp:\t0\n",
        ] {
            assert!(status_sealed(unknown), "{unknown:?} must count as sealed");
        }
    }

    /// The live kernel agrees with the parser on this test thread. Reads
    /// through the production path, so a kernel without `/proc/thread-self`
    /// (pre-3.17) takes the same `/proc/self/task/<tid>` fallback.
    #[cfg(target_os = "linux")]
    #[test]
    fn live_status_matches_parser() {
        let status = super::imp::read_thread_status()
            .expect("neither /proc/thread-self nor /proc/self/task/<tid> status is readable");
        assert_eq!(super::process_sealed(), super::imp::status_sealed(&status));
    }

    /// Seccomp is per thread: a filter on one worker thread seals that
    /// thread's answer and leaves the leader's alone. Reading the leader's
    /// `/proc/self/status` instead would report the worker unsealed.
    #[cfg(target_os = "linux")]
    #[test]
    fn worker_thread_filter_is_seen_by_that_thread() {
        if super::process_sealed() {
            // Already confined (CI in a seccomp container): no unsealed
            // baseline to contrast with.
            eprintln!("skipped: test process already under seccomp");
            return;
        }
        let worker_sealed = std::thread::spawn(|| {
            install_allow_all_filter_on_this_thread();
            super::process_sealed()
        })
        .join()
        .unwrap();
        assert!(worker_sealed, "worker with a filter must read as sealed");
        assert!(
            !super::process_sealed(),
            "the filter must not leak to the thread that did not install it"
        );
    }

    /// Allow-all filter, no TSYNC: affects only the calling thread.
    #[cfg(target_os = "linux")]
    fn install_allow_all_filter_on_this_thread() {
        let mut allow = [libc::sock_filter {
            code: (libc::BPF_RET | libc::BPF_K) as u16,
            jt: 0,
            jf: 0,
            k: libc::SECCOMP_RET_ALLOW,
        }];
        let prog = libc::sock_fprog {
            len: allow.len() as u16,
            filter: allow.as_mut_ptr(),
        };
        // SAFETY: plain prctl calls; `prog` outlives them and points at a
        // valid one-instruction program. prctl is variadic and the kernel
        // reads each argument as `unsigned long`, so every one is passed at
        // that width (a bare `0` would be an `int` with undefined high bits).
        unsafe {
            let zero: libc::c_ulong = 0;
            assert_eq!(
                libc::prctl(
                    libc::PR_SET_NO_NEW_PRIVS,
                    1 as libc::c_ulong,
                    zero,
                    zero,
                    zero
                ),
                0
            );
            assert_eq!(
                libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER as libc::c_ulong,
                    &prog as *const libc::sock_fprog,
                ),
                0
            );
        }
    }
}
