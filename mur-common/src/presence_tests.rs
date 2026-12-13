use super::*;

/// launchd (pid 1) never runs under a Seatbelt profile. A probe stuck at
/// `true` would turn every consent gate into "nobody can answer".
#[cfg(target_os = "macos")]
#[test]
fn launchd_is_not_sealed() {
    assert!(!pid_sealed(1));
}

/// Inside a sandbox, no tty can make a person appear.
#[test]
fn sandboxed_process_is_never_a_human_terminal() {
    if sandboxed() {
        assert!(!human_terminal());
        assert!(!human_stdin());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn seccomp_filter_mode_counts_as_sandboxed() {
    use super::imp::seccomp_filtered;
    assert!(seccomp_filtered(
        "Name:\tx\nSeccomp:\t2\nSeccomp_filters:\t1\n"
    ));
    assert!(!seccomp_filtered("Name:\tx\nSeccomp:\t0\n"));
    // Strict mode (1) is not MUR's filter, and a missing line is not either.
    assert!(!seccomp_filtered("Seccomp:\t1\n"));
    assert!(!seccomp_filtered("Name:\tx\n"));
}
