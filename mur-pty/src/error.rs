//! Errors a PTY client sees.

use crate::wire::ErrorCode;

#[derive(Debug, thiserror::Error)]
pub enum PtyError {
    /// The broker answered and said no.
    #[error("pty broker refused the request: {0}")]
    Refused(ErrorCode),
    /// No broker to talk to: env var unset or invalid, or the broker is gone.
    #[error("pty broker unavailable: {0}")]
    Unavailable(String),
    /// The broker answered with something this client cannot use.
    #[error("malformed pty broker reply: {0}")]
    Protocol(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
