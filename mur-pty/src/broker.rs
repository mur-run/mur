//! The broker loop: allocate PTY pairs for whoever holds the client end.
//!
//! Invariants (spec D2L):
//! 1. No path from a request: the allocator opens only `/dev/ptmx` and the
//!    peer of the master it just made. No request field can name a tty.
//! 2. It never runs a program. The client starts whatever goes on the slave,
//!    inside the sandbox.
//! 3. Bounded: at most `max_open` live pairs. The broker closes its own copies
//!    right after sending, so a dead client's slave still sees hangup, and
//!    frees a slot only once the kernel has released the pair's number.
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
    /// Drop from `handed_out` every pair neither end of which is held any
    /// more. A pair that cannot be proven closed must stay.
    fn forget_closed(&mut self, handed_out: &mut Vec<String>);
}

/// The production allocator: `/dev/ptmx` plus `TIOCGPTPEER`.
///
/// `/dev/pts/N` existing proves a pair is live, but its absence does not prove
/// it closed: devpts removes the node when the *master* closes, while the
/// number stays allocated until the slave closes too. So a pair whose node is
/// gone is forgotten only once the kernel hands its number out again (see
/// `pty::released_numbers`). A number reused by another session meanwhile only
/// over-counts, which errs toward `limit`, never past it.
///
/// Known limit: proving a number free means holding a master for every free
/// number below it. If the host has so many that this process runs out of fds
/// first, that slot stays counted until a later check can reach the number.
#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
pub struct DevPtmx;

#[cfg(target_os = "linux")]
impl Allocator for DevPtmx {
    fn open(&mut self, rows: u16, cols: u16) -> io::Result<PtyPair> {
        crate::pty::open_ptmx(rows, cols)
    }
    fn forget_closed(&mut self, handed_out: &mut Vec<String>) {
        for attempt in 0..RELEASE_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(RELEASE_RETRY);
            }
            let doubtful: Vec<u32> = handed_out
                .iter()
                .filter(|pts| !std::path::Path::new(pts).exists())
                .filter_map(|pts| pts_number(pts))
                .collect();
            if doubtful.is_empty() {
                return;
            }
            let released = crate::pty::released_numbers(&doubtful);
            if !released.is_empty() {
                handed_out.retain(|pts| pts_number(pts).is_none_or(|n| !released.contains(&n)));
                return;
            }
        }
    }
}

/// The kernel may release a number shortly after the last close returns, so a
/// client that closes a pair and reopens at once gets a moment.
#[cfg(target_os = "linux")]
const RELEASE_ATTEMPTS: u32 = 5;
#[cfg(target_os = "linux")]
const RELEASE_RETRY: std::time::Duration = std::time::Duration::from_millis(10);

#[cfg(target_os = "linux")]
fn pts_number(pts: &str) -> Option<u32> {
    pts.rsplit('/').next()?.parse().ok()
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

    /// Serve until no request can arrive any more: every holder of the client
    /// end is gone, or one of them shut it down for writing, which applies to
    /// all of them.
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
        if self.handed_out.len() >= self.max_open {
            self.allocator.forget_closed(&mut self.handed_out);
        }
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
        // Getting a number we handed out before proves that pair is closed.
        self.handed_out.retain(|pts| *pts != pair.pts);
        if sent.is_ok() {
            self.handed_out.push(pair.pts.clone());
        }
        // `pair` drops here: the broker keeps no copy of either end.
    }

    /// Pairs counted against the limit. May include closed ones: they are only
    /// weeded out when the limit is reached.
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
