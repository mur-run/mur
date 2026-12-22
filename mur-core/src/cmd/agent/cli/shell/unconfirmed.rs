//! The error a wait ends with when the child's exit was never observed.

/// Why a wait gave up: the child's exit status was never observed, and a
/// `SIGKILL` of its group was attempted to end the job. Carried inside the `io::Error` so
/// the card can tell it from a job that a signal ended (#3027).
#[cfg(unix)]
#[derive(Debug)]
pub(super) struct UnconfirmedExit {
    pub(super) failures: usize,
    /// `signal_group`'s answer: `false` means a live group may remain.
    pub(super) killed: bool,
    pub(super) last: std::io::Error,
}

#[cfg(unix)]
impl std::fmt::Display for UnconfirmedExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "exit not confirmed after {} failed reaps in a row; process group {}: {}",
            self.failures,
            if self.killed {
                "killed"
            } else {
                "could not be killed"
            },
            self.last
        )
    }
}

#[cfg(unix)]
impl std::error::Error for UnconfirmedExit {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.last)
    }
}

/// `Some` if a failed [`super::reap::Waiter::wait`] is the give-up described by
/// [`UnconfirmedExit`], holding whether its group was killed.
#[cfg(unix)]
pub(super) fn unconfirmed_kill(e: &std::io::Error) -> Option<bool> {
    e.get_ref()?
        .downcast_ref::<UnconfirmedExit>()
        .map(|u| u.killed)
}

/// Windows waits through tokio alone and never gives up this way.
#[cfg(not(unix))]
pub(super) fn unconfirmed_kill(_: &std::io::Error) -> Option<bool> {
    None
}
