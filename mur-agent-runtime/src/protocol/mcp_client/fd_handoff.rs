//! Pass a secret to an MCP child through an inherited pipe. See `state_key`
//! for why a pipe, and for the ordering and close-on-exec caveats.

use secrecy::{ExposeSecret, SecretString};
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

/// Load `payload` into a fresh pipe and name its read end to `cmd` in `env`.
/// Keep the returned fd open until the child has been spawned.
///
/// The write happens before the child exists, so `payload` must fit in the
/// pipe buffer, and must end with the newline its reader stops at.
pub(super) fn arm(
    cmd: &mut Command,
    env: &str,
    payload: &SecretString,
) -> std::io::Result<OwnedFd> {
    let (read, mut write) = std::io::pipe()?;
    write.write_all(payload.expose_secret().as_bytes())?;
    drop(write);
    let read = OwnedFd::from(read);
    let fd = read.as_raw_fd();
    cmd.env(env, fd.to_string());
    // SAFETY: async-signal-safe libc calls only, on an fd this process owns
    // and keeps open across the fork (the caller holds `read`).
    unsafe {
        cmd.pre_exec(move || {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(read)
}
