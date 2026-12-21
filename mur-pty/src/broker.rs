//! The broker loop: allocate PTY pairs for whoever holds the client end.
//!
//! Invariants (spec D2L):
//! 1. No path from a request: the allocator opens only `/dev/ptmx` and the
//!    peer of the master it just made. No request field can name a tty.
//! 2. It never runs a program. The client starts whatever goes on the slave,
//!    inside the sandbox.
//! 3. Bounded: at most `max_open` live pairs. The broker closes its own copies
//!    right after sending and counts liveness by whether the device it handed
//!    out still exists, so a dead client's slave still sees hangup.
//! 4. Malformed input is dropped, not fatal.
//!
//! Sandboxing the broker process itself (its own Landlock + seccomp) is the
//! runtime's job, not this crate's.

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use crate::fdpass::{self, Received};
use crate::pty::PtyPair;
use crate::socket::{is_message_socket, peer_gone};
use crate::wire::{ErrorCode, Reply, Request};
use crate::{DEFAULT_MAX_OPEN, MAX_MESSAGE_BYTES};

/// Where pairs come from and how the broker tells one is still in use.
pub trait Allocator {
    fn open(&mut self, rows: u16, cols: u16) -> io::Result<PtyPair>;
    /// True while some process still holds either end of the pair handed out
    /// as `pts`.
    fn is_live(&self, pts: &str) -> bool;
}

/// The production allocator: `/dev/ptmx` plus `TIOCGPTPEER`.
///
/// devpts removes `/dev/pts/N` once both ends are closed, so existence is
/// liveness. A number reused by another session meanwhile only over-counts,
/// which errs toward `limit`, never past it.
#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
pub struct DevPtmx;

#[cfg(target_os = "linux")]
impl Allocator for DevPtmx {
    fn open(&mut self, rows: u16, cols: u16) -> io::Result<PtyPair> {
        crate::pty::open_ptmx(rows, cols)
    }
    fn is_live(&self, pts: &str) -> bool {
        std::path::Path::new(pts).exists()
    }
}

pub struct Broker<A> {
    sock: OwnedFd,
    allocator: A,
    max_open: usize,
    handed_out: Vec<String>,
}

impl<A: Allocator> Broker<A> {
    /// `sock` is the broker's end of the shared message socketpair.
    pub fn new(sock: OwnedFd, allocator: A) -> Self {
        Self {
            sock,
            allocator,
            max_open: DEFAULT_MAX_OPEN,
            handed_out: Vec::new(),
        }
    }

    pub fn with_max_open(mut self, max_open: usize) -> Self {
        self.max_open = max_open;
        self
    }

    /// Serve until every holder of the client end is gone.
    pub fn run(mut self) -> io::Result<()> {
        let mut buf = vec![0u8; MAX_MESSAGE_BYTES];
        loop {
            let received = match fdpass::recv(self.sock.as_fd(), &mut buf) {
                Ok(r) => r,
                Err(e) if is_hangup(&e) => return Ok(()),
                Err(e) => return Err(e),
            };
            if received.len == 0 && received.fds.is_empty() && peer_gone(self.sock.as_fd()) {
                return Ok(());
            }
            self.handle(&buf, received);
        }
    }

    fn handle(&mut self, buf: &[u8], received: Received) {
        let Received {
            len,
            fds,
            truncated,
        } = received;
        // The reply goes to the first passed fd, and only if it is a socket
        // of our kind: the broker never writes into anything else.
        let reply_sock = fds.first().filter(|fd| is_message_socket(fd.as_fd()));
        let Some(reply_sock) = reply_sock else {
            return;
        };
        let reply_sock = reply_sock.as_fd();
        if truncated || fds.len() != 1 {
            refuse(reply_sock, ErrorCode::BadRequest);
            return;
        }
        let Some(req) = Request::parse(&buf[..len]) else {
            refuse(reply_sock, ErrorCode::BadRequest);
            return;
        };
        self.handed_out.retain(|pts| self.allocator.is_live(pts));
        if self.handed_out.len() >= self.max_open {
            refuse(reply_sock, ErrorCode::Limit);
            return;
        }
        let pair = match self.allocator.open(req.rows, req.cols) {
            Ok(p) => p,
            Err(_) => {
                refuse(reply_sock, ErrorCode::Io);
                return;
            }
        };
        let reply = Reply::Opened {
            pts: pair.pts.clone(),
        };
        let sent = fdpass::send(
            reply_sock,
            &reply.to_bytes(),
            &[pair.master.as_fd(), pair.slave.as_fd()],
        );
        if sent.is_ok() {
            self.handed_out.push(pair.pts.clone());
        }
        // `pair` drops here: the broker keeps no copy of either end.
    }

    /// Pairs currently counted as live (for tests and diagnostics).
    pub fn live(&self) -> usize {
        self.handed_out.len()
    }

    pub fn as_raw_fd(&self) -> i32 {
        self.sock.as_raw_fd()
    }
}

fn refuse(reply_sock: BorrowedFd<'_>, code: ErrorCode) {
    // A client that already left cannot be told; nothing else to do.
    let _ = fdpass::send(reply_sock, &Reply::Refused(code).to_bytes(), &[]);
}

fn is_hangup(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionReset | io::ErrorKind::NotConnected | io::ErrorKind::BrokenPipe
    )
}

#[cfg(test)]
#[path = "broker_tests.rs"]
mod tests;
