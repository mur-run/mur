//! Client side: ask the broker for a pair over the inherited socket.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd, RawFd};

use crate::error::PtyError;
use crate::fdpass;
use crate::pty::PtyPair;
use crate::socket::{is_message_socket, message_pair, set_recv_timeout};
use crate::wire::{Reply, Request};
use crate::{BROKER_FD_ENV, MAX_MESSAGE_BYTES, REPLY_TIMEOUT};

#[derive(Debug)]
pub struct Client {
    sock: OwnedFd,
}

impl Client {
    /// Wrap a client end this process already owns.
    pub fn from_fd(sock: OwnedFd) -> Self {
        Self { sock }
    }

    /// Find the inherited broker socket named by [`BROKER_FD_ENV`].
    ///
    /// The fd is duplicated, not adopted, so the inherited number stays open
    /// for any child that inherits it too.
    pub fn from_env() -> Result<Self, PtyError> {
        let raw = std::env::var(BROKER_FD_ENV)
            .map_err(|_| PtyError::Unavailable(format!("{BROKER_FD_ENV} is not set")))?;
        Self::from_locator(&raw)
    }

    /// [`Client::from_env`] with the variable's value already read.
    pub fn from_locator(raw: &str) -> Result<Self, PtyError> {
        let fd: RawFd =
            raw.trim().parse().ok().filter(|n| *n >= 0).ok_or_else(|| {
                PtyError::Unavailable(format!("{BROKER_FD_ENV}={raw} is not an fd"))
            })?;
        // SAFETY: only borrowed for the checks and the dup below; a closed fd
        // fails fstat in `is_message_socket` before anything else touches it.
        let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
        if !is_message_socket(borrowed) {
            return Err(PtyError::Unavailable(format!(
                "{BROKER_FD_ENV}={fd} is not a broker socket"
            )));
        }
        let sock = borrowed.try_clone_to_owned()?;
        crate::socket::set_cloexec(std::os::fd::AsRawFd::as_raw_fd(&sock))?;
        Ok(Self { sock })
    }

    /// Ask for one pair sized `rows` x `cols`.
    pub fn open(&self, rows: u16, cols: u16) -> Result<PtyPair, PtyError> {
        let (mine, theirs) = message_pair()?;
        fdpass::send(
            self.sock.as_fd(),
            &Request::open(rows, cols).to_bytes(),
            &[theirs.as_fd()],
        )
        .map_err(|e| PtyError::Unavailable(format!("send to broker: {e}")))?;
        // Only the broker should hold the other end now, so a broker that
        // drops the request without answering reads as EOF, not a hang.
        drop(theirs);
        set_recv_timeout(mine.as_fd(), REPLY_TIMEOUT)?;
        let mut buf = vec![0u8; MAX_MESSAGE_BYTES];
        let received = fdpass::recv(mine.as_fd(), &mut buf).map_err(|e| match e.kind() {
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                PtyError::Unavailable("broker did not answer".into())
            }
            _ => PtyError::Io(e),
        })?;
        if received.len == 0 && received.fds.is_empty() {
            return Err(PtyError::Unavailable("broker closed the reply".into()));
        }
        if received.truncated {
            return Err(PtyError::Protocol("reply truncated".into()));
        }
        let reply = Reply::parse(&buf[..received.len]).map_err(PtyError::Protocol)?;
        match reply {
            Reply::Refused(code) => Err(PtyError::Refused(code)),
            Reply::Opened { pts } => {
                let mut fds = received.fds.into_iter();
                match (fds.next(), fds.next(), fds.next()) {
                    (Some(master), Some(slave), None) => Ok(PtyPair { master, slave, pts }),
                    _ => Err(PtyError::Protocol("expected exactly two fds".into())),
                }
            }
        }
    }
}
