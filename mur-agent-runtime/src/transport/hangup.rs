//! Notice a socket peer that hung up while nothing reads its connection.
//!
//! A connection serves one request at a time, so while a turn runs (or waits
//! on an approval) its read loop is parked inside `dispatch` and never sees
//! EOF. Until now the only sign of a vanished client was a failed write, and
//! an A2A v1 stream writes nothing while an approval waits (it drops the
//! legacy heartbeat), so its client could leave unnoticed for good.
//!
//! This watches the socket for a *full* close instead, without reading it.
//! A half-close (`shutdown(SHUT_WR)`, e.g. `nc -N`) is deliberately not a
//! hangup: such a client still reads its reply. Plain readability or `POLLHUP`
//! cannot tell the two apart (macOS raises `POLLHUP` for a half-close too);
//! write-side closure can: kqueue sets `EV_EOF` on the write filter and epoll
//! raises `EPOLLHUP` only once the peer has fully closed (a half-close yields
//! just `EPOLLRDHUP`), which tokio reports
//! as [`Ready::WRITE_CLOSED`](tokio::io::Ready::WRITE_CLOSED).

use std::os::fd::OwnedFd;

use tokio::io::Interest;
use tokio::io::unix::AsyncFd;

/// Resolves once the peer on `fd` has fully closed the connection; never
/// resolves when `fd` is `None` or cannot be watched (the old behaviour:
/// a hangup is then noticed only by a failed write).
///
/// Pass a duplicate of the connection's descriptor
/// ([`std::os::fd::AsFd::as_fd`] + `try_clone_to_owned`), never the
/// stream's own registration: clearing readiness here must not stall the
/// connection's writer.
pub async fn hung_up(fd: Option<OwnedFd>) {
    let Some(afd) = fd.and_then(|fd| AsyncFd::with_interest(fd, Interest::WRITABLE).ok()) else {
        return std::future::pending().await;
    };
    loop {
        let Ok(mut guard) = afd.ready(Interest::WRITABLE).await else {
            // The reactor cannot watch it any more; stay silent rather than
            // call a live client gone.
            return std::future::pending().await;
        };
        if guard.ready().is_write_closed() {
            return;
        }
        // Merely writable: wait for the next edge (a drained buffer or EOF).
        guard.clear_ready_matching(tokio::io::Ready::WRITABLE);
    }
}
