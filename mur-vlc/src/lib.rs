//! VLC control for MUR's media tools (#3103).
//!
//! VLC's HTTP password is worth more than playback: the interface also lists
//! directories and runs stream-output commands, outside every sandbox. So:
//!
//! - [`Vlc`] starts and drives VLC. It needs `<mur_home>/secrets`, which no
//!   sandboxed agent can read, so only unsandboxed processes can use it.
//! - [`Client`] is the sandboxed side: it asks the runtime's VLC broker, over
//!   an inherited socket, for the fixed operations in [`Request`].
//!
//! What an agent may open is decided by the runtime, not here.

mod control;
pub mod wire;

#[cfg(unix)]
mod client;

pub use control::{Confine, Launch, Vlc};
pub use mur_common::media::VlcStatus;
pub use wire::{Action, Reply, Request};

#[cfg(unix)]
pub use client::Client;

/// Number of the inherited broker socket, [`BROKER_DOWN`] or [`BROKER_DENIED`].
/// Unset outside an agent. Only a locator: forging it gives a process nothing it does not already hold.
pub const BROKER_FD_ENV: &str = "MUR_VLC_BROKER_FD";
/// Value of [`BROKER_FD_ENV`] when the agent has the grant but no broker.
pub const BROKER_DOWN: &str = "down";
/// Value of [`BROKER_FD_ENV`] when the agent lacks the `processes.vlc` grant.
pub const BROKER_DENIED: &str = "denied";

#[derive(Debug, thiserror::Error)]
pub enum VlcError {
    #[error("VLC is not running; open something with vlc_open first")]
    NotRunning,
    #[error("VLC not found; install it or set MUR_VLC_PATH")]
    NotInstalled,
    #[error("VLC did not start its control interface in time")]
    StartTimeout,
    #[error("VLC produced no frame (is a video playing?)")]
    NoFrame,
    #[error(
        "this agent may not control VLC; the user can allow it with `mur agent perm allow-vlc`"
    )]
    NotGranted,
    #[error("the VLC broker is not running; restart this agent (agents can use VLC only on macOS)")]
    BrokerDown,
    #[error("the VLC broker did not answer in time")]
    BrokerTimeout,
    /// The broker's own words: a policy refusal or a VLC failure.
    #[error("{0}")]
    Refused(String),
    #[error("VLC control: {0}")]
    Http(#[from] reqwest::Error),
    #[error("VLC control: {0}")]
    Io(#[from] std::io::Error),
    #[error("unexpected VLC data: {0}")]
    Json(#[from] serde_json::Error),
}
