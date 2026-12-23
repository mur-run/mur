//! Message-oriented unix socketpairs.
//!
//! Linux uses `SOCK_SEQPACKET` as the spec asks: messages stay atomic and a
//! closed peer reads as EOF. macOS has no `AF_UNIX` seqpacket
//! (`EPROTONOSUPPORT`), and needs no broker in production (D2 grants
//! `openpty` directly), so there the pair is `SOCK_DGRAM`, which keeps the
//! same message boundaries and lets the crate's tests run on a Mac.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

#[cfg(target_os = "linux")]
const SOCKET_KIND: libc::c_int = libc::SOCK_SEQPACKET;
#[cfg(not(target_os = "linux"))]
const SOCKET_KIND: libc::c_int = libc::SOCK_DGRAM;

/// A close-on-exec message socketpair.
pub fn message_pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as RawFd; 2];
    #[cfg(target_os = "linux")]
    let kind = SOCKET_KIND | libc::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let kind = SOCKET_KIND;
    // SAFETY: `fds` is a valid two-element buffer.
    if unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socketpair succeeded, so both fds are fresh and ours.
    let pair = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [&pair.0, &pair.1] {
        prepare(fd.as_raw_fd())?;
    }
    Ok(pair)
}

/// Per-fd setup the platform cannot do in `socketpair` itself.
fn prepare(fd: RawFd) -> io::Result<()> {
    #[cfg(not(target_os = "linux"))]
    {
        set_cloexec(fd)?;
        let one: libc::c_int = 1;
        // SAFETY: valid fd and a properly sized option value.
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&one as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(target_os = "linux")]
    let _ = fd;
    Ok(())
}

pub(crate) fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: plain fcntl on an fd the caller owns.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// True when `fd` is open and is a socket of the kind [`message_pair`] makes.
pub fn is_message_socket(fd: BorrowedFd<'_>) -> bool {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fstat writes a full `stat` into `st` on success.
    if unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: fstat succeeded.
    let st = unsafe { st.assume_init() };
    if st.st_mode & libc::S_IFMT != libc::S_IFSOCK {
        return false;
    }
    let mut kind: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: valid fd, `kind`/`len` sized for SO_TYPE.
    let rc = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&mut kind as *mut libc::c_int).cast(),
            &mut len,
        )
    };
    rc == 0 && kind == SOCKET_KIND
}

/// Bound how long a blocking receive on `fd` may wait.
pub fn set_recv_timeout(fd: BorrowedFd<'_>, timeout: Duration) -> io::Result<()> {
    let tv = libc::timeval {
        tv_sec: timeout.as_secs() as libc::time_t,
        tv_usec: timeout.subsec_micros() as libc::suseconds_t,
    };
    // SAFETY: valid fd and a properly sized timeval.
    let rc = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&tv as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// True when no peer of `fd` can send any more: all closed, or one of them
/// shut the socket down for writing, which applies to every holder.
///
/// A zero-length message and EOF both read as 0 bytes; this tells them apart.
/// A write shutdown raises only `POLLRDHUP`, never `POLLHUP`.
pub(crate) fn peer_gone(fd: BorrowedFd<'_>) -> bool {
    #[cfg(target_os = "linux")]
    const READ_HANGUP: libc::c_short = libc::POLLRDHUP;
    #[cfg(not(target_os = "linux"))]
    const READ_HANGUP: libc::c_short = 0;
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN | READ_HANGUP,
        revents: 0,
    };
    // SAFETY: one valid pollfd, zero timeout.
    let n = unsafe { libc::poll(&mut p, 1, 0) };
    n > 0 && p.revents & (READ_HANGUP | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}
