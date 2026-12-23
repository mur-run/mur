//! The error a wait ends with when the child's exit was never observed.

use super::run::ShellEnd;

/// What became of a signal to a job's process group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(unix), allow(dead_code))]
pub enum GroupKill {
    /// Sent, or the group was already gone.
    Done,
    /// Not sent: the number is no longer ours to signal (#3021). Members of
    /// the group may still be running.
    NotOurs,
    /// Refused for every member (`EPERM`): a live group of ours may remain.
    Denied,
}

impl GroupKill {
    /// Whether there is nothing left to retry, so the claim can go.
    #[cfg(unix)]
    pub(super) fn settled(self) -> bool {
        self != GroupKill::Denied
    }

    /// The outcome in words, for the card and the error alike.
    pub(super) fn describe(self) -> &'static str {
        match self {
            GroupKill::Done => "process group signalled or already gone",
            GroupKill::NotOurs => {
                "process was reaped elsewhere, so its group was not signalled and may still be running"
            }
            GroupKill::Denied => "process group could not be killed and may still be running",
        }
    }
}

/// Why a wait gave up: the child's exit status was never observed, and a
/// `SIGKILL` of its group was attempted to end the job. Carried inside the
/// `io::Error` so the card can tell it from a job that a signal ended (#3027).
#[cfg(unix)]
#[derive(Debug)]
pub(super) struct UnconfirmedExit {
    pub(super) failures: usize,
    pub(super) kill: GroupKill,
    pub(super) last: std::io::Error,
}

#[cfg(unix)]
impl std::fmt::Display for UnconfirmedExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "exit not confirmed after {} failed reaps in a row; {}: {}",
            self.failures,
            self.kill.describe(),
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
/// [`UnconfirmedExit`], holding what became of the kill.
#[cfg(unix)]
pub(super) fn unconfirmed_kill(e: &std::io::Error) -> Option<GroupKill> {
    e.get_ref()?
        .downcast_ref::<UnconfirmedExit>()
        .map(|u| u.kill)
}

/// Windows waits through tokio alone and never gives up this way.
#[cfg(not(unix))]
pub(super) fn unconfirmed_kill(_: &std::io::Error) -> Option<GroupKill> {
    None
}

/// Whether a failed wait means something else reaped the child (`ECHILD`).
#[cfg(unix)]
pub(super) fn reaped_elsewhere(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(libc::ECHILD)
}

/// Windows has no reaping: the process handle keeps the exit status.
#[cfg(not(unix))]
pub(super) fn reaped_elsewhere(_: &std::io::Error) -> bool {
    false
}

/// The ending of a run the user cancelled, given how its wait ended and
/// whether any signal went out.
///
/// An unsent signal alone proves nothing: a child that exited normally just
/// before the cancel has its claim released too. Only a wait that found the
/// child reaped elsewhere makes it a withheld one.
pub(super) fn end_of_cancel(waited: Option<&ShellEnd>, signalled: bool) -> ShellEnd {
    match waited {
        Some(
            ShellEnd::ReapedElsewhere
            | ShellEnd::Unconfirmed {
                kill: GroupKill::NotOurs,
            },
        ) if !signalled => ShellEnd::CancelWithheld,
        _ => ShellEnd::Cancelled,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::run::{run, spawn};
    use super::*;

    /// #3082: the UI went away mid-run, so nobody saw the ending. That is
    /// unknown, not a signal.
    #[tokio::test]
    async fn a_run_whose_ui_is_gone_ends_unknown() {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        drop(rx);
        let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        // Outlives its output, so the failed send comes before the exit.
        let waiter = spawn("echo hi; sleep 1", None).await.expect("spawn");
        let end = run(waiter, 1, tx, cancel_rx, None).await;
        assert_eq!(end, ShellEnd::Unknown(None));
        assert_eq!(end.card_tail().as_deref(), Some("[exit status unknown]"));
        assert!(end.reaches_agent());
    }

    /// An unknown ending does not turn a cancel into a withheld one.
    #[test]
    fn a_cancel_with_an_unknown_ending_is_a_plain_cancel() {
        for why in [None, Some("injected".to_string())] {
            let waited = ShellEnd::Unknown(why);
            assert_eq!(end_of_cancel(Some(&waited), false), ShellEnd::Cancelled);
        }
    }
}
