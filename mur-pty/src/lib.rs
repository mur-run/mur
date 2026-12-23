//! PTYs for sandboxed agents.
//!
//! Two ways to get a pseudo-terminal pair:
//!
//! - **macOS**: the sandbox profile allows `openpty()` when the agent holds
//!   `processes.pty`, so [`open_local`] allocates in-process.
//! - **Linux**: Landlock cannot grant `/dev/ptmx` without also exposing every
//!   other session's `/dev/pts/N`, so a small broker started before the seal
//!   allocates pairs and hands the two fds over a socket ([`broker`],
//!   [`client`]). The broker never runs a program and never opens a path a
//!   request names.
//!
//! Both the runtime (broker side) and `mur-core` (client side) speak the wire
//! in [`wire`], and `mur-agent-runtime` must not depend on `mur-core`, so the
//! protocol lives in its own crate.
//!
//! This crate holds no sandbox or entitlement logic: whether a broker exists
//! at all is decided by the runtime from `processes.pty`.

pub mod error;
pub mod wire;

#[cfg(unix)]
pub mod broker;
#[cfg(unix)]
pub mod client;
#[cfg(target_os = "linux")]
mod devptmx;
#[cfg(unix)]
pub mod fdpass;
#[cfg(unix)]
mod pty;
#[cfg(unix)]
pub mod socket;

pub use error::PtyError;
pub use wire::{ErrorCode, PROTOCOL_VERSION, Reply, Request};

#[cfg(unix)]
pub use broker::{Allocator, Broker};
#[cfg(unix)]
pub use client::Client;
#[cfg(target_os = "linux")]
pub use devptmx::DevPtmx;
#[cfg(unix)]
pub use pty::{PtyPair, open_local, set_window_size};

/// Environment variable carrying the number of the inherited broker socket.
///
/// Only a locator: a process without the fd itself gets nothing from forging
/// it, and [`Client::from_env`] checks the number refers to a socket.
pub const BROKER_FD_ENV: &str = "MUR_PTY_BROKER_FD";

/// Environment variable carrying the read end of the runtime's lifeline pipe.
///
/// Only the runtime holds the write end and nothing is ever written, so the
/// pipe becoming readable means the runtime is gone. `mur pty start` sessions
/// outlive the bash call that made them and watch this to end with the agent.
pub const LIFELINE_FD_ENV: &str = "MUR_PTY_LIFELINE_FD";

/// Directory under an agent's scratch dir (`$TMPDIR`) that holds its
/// `mur pty` sessions: sockets and auth tokens. The runtime's sandbox keeps
/// every other agent out of it by this name, so both sides take it from here.
pub const SESSION_DIR: &str = "mur-pty";

/// Live pairs one broker hands out at once (spec Open Question 4).
pub const DEFAULT_MAX_OPEN: usize = 8;

/// Largest request or reply accepted on the wire, in bytes. Anything longer
/// is truncated by the kernel and answered with `bad_request`.
pub const MAX_MESSAGE_BYTES: usize = 1024;

/// Most fds one message may carry; extra ones are closed on receipt.
pub const MAX_PASSED_FDS: usize = 4;

/// How long a client waits for the broker's reply.
pub const REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
