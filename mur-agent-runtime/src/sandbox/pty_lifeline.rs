//! Tells `mur pty start` sessions that their agent has stopped.
//!
//! A session leaves the bash call's process group on purpose, so nothing the
//! runtime kills on its way out reaches it. Each bash child instead inherits
//! the read end of a pipe whose write end only this process holds (it is
//! close-on-exec). However the runtime ends, SIGKILL included, the kernel
//! closes that end and every session sees the hangup.

use std::io::{PipeReader, PipeWriter};
use std::os::fd::AsRawFd;
use std::sync::OnceLock;

static LIFELINE: OnceLock<(PipeReader, PipeWriter)> = OnceLock::new();

/// Create the pipe. Only for an agent that may have PTYs; every other
/// agent's bash children get neither the fd nor the variable.
pub fn install() {
    match std::io::pipe() {
        Ok(pipe) => drop(LIFELINE.set(pipe)),
        Err(e) => {
            tracing::warn!(error = %e, "no pty lifeline; a pty session could outlive the agent")
        }
    }
}

/// Let one bash child, and the sessions it starts, see this process end.
/// A no-op unless [`install`] ran.
pub fn arm_child(cmd: &mut tokio::process::Command) {
    let Some((read, _write)) = LIFELINE.get() else {
        return;
    };
    let fd = read.as_raw_fd();
    cmd.env(mur_pty::LIFELINE_FD_ENV, fd.to_string());
    // SAFETY: fcntl only, async-signal-safe, on the child's fd table.
    unsafe {
        cmd.pre_exec(move || super::pty_broker::clear_cloexec(fd));
    }
}
