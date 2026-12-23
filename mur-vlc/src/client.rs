//! The sandboxed side: ask the broker over the inherited socket.

use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd, RawFd};
use std::time::Duration;

use mur_common::media::VlcStatus;
use mur_pty::{fdpass, socket};

use crate::wire::{MAX_MESSAGE_BYTES, Reply, Request};
use crate::{BROKER_DENIED, BROKER_FD_ENV, VlcError};

/// Longer than the broker's slowest operation: checking a URL's redirects,
/// then starting VLC and waiting for its interface.
const REPLY_TIMEOUT: Duration = Duration::from_secs(45);

pub struct Client {
    sock: OwnedFd,
}

impl Client {
    pub fn from_fd(sock: OwnedFd) -> Self {
        Self { sock }
    }

    /// `None` when no broker was handed to this process; an error when one
    /// was promised and is not usable.
    pub fn from_env() -> Option<Result<Self, VlcError>> {
        let raw = std::env::var(BROKER_FD_ENV).ok()?;
        Some(Self::from_locator(&raw))
    }

    fn from_locator(raw: &str) -> Result<Self, VlcError> {
        if raw == BROKER_DENIED {
            return Err(VlcError::NotGranted);
        }
        let fd: RawFd = raw
            .parse()
            .ok()
            .filter(|n| *n > 2)
            .ok_or(VlcError::BrokerDown)?;
        // SAFETY: borrowed only for the type check and the dup; a closed fd
        // fails fstat first.
        let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
        if !socket::is_message_socket(borrowed) {
            return Err(VlcError::BrokerDown);
        }
        Ok(Self::from_fd(borrowed.try_clone_to_owned()?))
    }

    /// Send a request whose answer is a status.
    pub fn status_of(&self, request: &Request) -> Result<VlcStatus, VlcError> {
        match self.call(request)? {
            (Reply::Status(s), _) => Ok(s),
            _ => Err(VlcError::Refused("unexpected broker reply".into())),
        }
    }

    /// The current frame as an open PNG file.
    pub fn snapshot(&self) -> Result<File, VlcError> {
        match self.call(&Request::Snapshot)? {
            (Reply::Frame, Some(fd)) => Ok(File::from(fd)),
            _ => Err(VlcError::Refused("unexpected broker reply".into())),
        }
    }

    fn call(&self, request: &Request) -> Result<(Reply, Option<OwnedFd>), VlcError> {
        let bytes = serde_json::to_vec(request)?;
        if bytes.len() > MAX_MESSAGE_BYTES {
            return Err(VlcError::Refused("the path or URL is too long".into()));
        }
        let (mine, theirs) = socket::message_pair()?;
        fdpass::send(self.sock.as_fd(), &bytes, &[theirs.as_fd()])
            .map_err(|_| VlcError::BrokerDown)?;
        // Only the broker holds the other end now, so its death reads as EOF.
        drop(theirs);
        socket::set_recv_timeout(mine.as_fd(), REPLY_TIMEOUT)?;
        let mut buf = vec![0u8; MAX_MESSAGE_BYTES];
        let got = fdpass::recv(mine.as_fd(), &mut buf).map_err(|e| match e.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => VlcError::BrokerTimeout,
            _ => VlcError::BrokerDown,
        })?;
        if got.len == 0 {
            return Err(VlcError::BrokerDown);
        }
        match serde_json::from_slice(&buf[..got.len])? {
            Reply::Error(e) => Err(VlcError::Refused(e)),
            reply => Ok((reply, got.fds.into_iter().next())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_promised_but_missing_broker_is_reported_as_down() {
        for raw in [crate::BROKER_DOWN, "", "1", "999"] {
            assert!(
                matches!(Client::from_locator(raw), Err(VlcError::BrokerDown)),
                "{raw}"
            );
        }
    }

    #[test]
    fn a_missing_grant_is_not_reported_as_down() {
        let got = Client::from_locator(BROKER_DENIED);
        assert!(matches!(got, Err(VlcError::NotGranted)));
    }

    #[test]
    fn a_dead_broker_is_an_error_not_a_hang() {
        let (broker, client) = socket::message_pair().unwrap();
        drop(broker);
        let err = Client::from_fd(client).snapshot().unwrap_err();
        assert!(matches!(err, VlcError::BrokerDown), "{err}");
    }
}
