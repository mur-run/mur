//! Transport layer.
pub mod stdin_thread;
pub mod stdio;

#[cfg(unix)]
pub mod hangup;
#[cfg(unix)]
pub mod unix_socket;

pub mod noise;

pub mod tcp;
pub mod tcp_dispatch;

/// Track C5 / M5.2 — HTTP webhook receiver.
pub mod webhook;
