//! The broker process: check each request against the agent's grants, then
//! let [`mur_vlc::Vlc`] carry it out.

use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

use mur_pty::{fdpass, socket};
use mur_vlc::wire::MAX_MESSAGE_BYTES;
use mur_vlc::{Reply, Request, Vlc};
use url::Url;

use super::authorize::{Grants, authorize};
use super::{READY, SUBCOMMAND, web};

/// When `argv` names the broker subcommand, serve and exit; otherwise return.
pub fn exit_if_broker(argv: &[String]) {
    if argv.get(1).map(String::as_str) != Some(SUBCOMMAND) {
        return;
    }
    // Until the handshake the parent logs our stdout, so failures go there.
    let code = match prepare(argv) {
        Ok((sock, grants, vlc)) => {
            println!("{READY}");
            // SAFETY: our own stdout, not used again; the parent reads EOF.
            unsafe { libc::close(libc::STDOUT_FILENO) };
            i32::from(serve(&sock, &mut |r| handle(&grants, &vlc, r)).is_err())
        }
        Err(e) => {
            println!("{e}");
            1
        }
    };
    std::process::exit(code);
}

fn prepare(argv: &[String]) -> io::Result<(OwnedFd, Grants, Vlc)> {
    let usage = || io::Error::new(io::ErrorKind::InvalidInput, "usage: vlc-broker <fd>");
    let fd: RawFd = argv
        .get(2)
        .and_then(|s| s.parse().ok())
        .filter(|n| *n > 2)
        .ok_or_else(usage)?;
    // SAFETY: borrowed only for the type check; a closed fd fails fstat.
    if !socket::is_message_socket(unsafe { BorrowedFd::borrow_raw(fd) }) {
        return Err(usage());
    }
    // SAFETY: the parent passed this fd for us alone.
    let sock = unsafe { OwnedFd::from_raw_fd(fd) };
    // VLC outlives us. If it inherited this end, clients would never see the
    // broker go away.
    socket::set_cloexec(sock.as_raw_fd())?;
    let mut raw = Vec::new();
    io::stdin().read_to_end(&mut raw)?;
    let grants: Grants = serde_json::from_slice(&raw)?;
    let vlc = agent_vlc(&grants)?;
    Ok((sock, grants, vlc))
}

/// This agent's own VLC, in a sandbox no wider than the agent's.
#[cfg(target_os = "macos")]
fn agent_vlc(grants: &Grants) -> io::Result<Vlc> {
    let agent = grants
        .agent_home
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::other("the agent home has no name"))?;
    let owned = grants.clone();
    let readable = super::confine::readable(grants);
    let confine =
        move |launch: &mur_vlc::Launch| super::confine::profile(&owned, &readable, launch);
    Vlc::confined(&grants.mur_home, agent, Box::new(confine)).map_err(io::Error::other)
}

/// No verified way to confine VLC here yet, so agents get none.
#[cfg(not(target_os = "macos"))]
fn agent_vlc(_: &Grants) -> io::Result<Vlc> {
    Err(io::Error::other(
        "agents can control VLC only on macOS for now",
    ))
}

/// How often an idle broker checks that a client is left. macOS does not wake
/// a blocked receive when the last peer closes; only the next one fails.
const IDLE_CHECK: Duration = Duration::from_secs(2);

type Answer = (Reply, Option<OwnedFd>);

fn handle(grants: &Grants, vlc: &Vlc, request: Request) -> Answer {
    let status = match request {
        Request::Open { source } => match permitted(grants, &source) {
            Ok(mrl) => vlc.open(&mrl),
            Err(why) => return (Reply::error(why), None),
        },
        Request::Playback(action) => vlc.playback(action),
        Request::Status => vlc.status(),
        Request::Snapshot => {
            return match vlc.snapshot() {
                Ok(file) => (Reply::Frame, Some(file.into())),
                Err(e) => (Reply::error(e), None),
            };
        }
    };
    (status.map_or_else(Reply::error, Reply::Status), None)
}

fn permitted(grants: &Grants, source: &str) -> Result<String, String> {
    let mrl = authorize(grants, source)?;
    match Url::parse(&mrl) {
        Ok(url) if url.scheme() != "file" => web::settle(&grants.outbound, url).map(String::from),
        _ => Ok(mrl),
    }
}

/// Answer requests one at a time until every client end is closed.
fn serve(sock: &OwnedFd, handle: &mut dyn FnMut(Request) -> Answer) -> io::Result<()> {
    socket::set_recv_timeout(sock.as_fd(), IDLE_CHECK)?;
    let mut buf = vec![0u8; MAX_MESSAGE_BYTES];
    loop {
        let got = match fdpass::recv(sock.as_fd(), &mut buf) {
            Ok(got) => got,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => return Ok(()),
            Err(e) => return Err(e),
        };
        if got.len == 0 && got.fds.is_empty() && socket::peer_gone(sock.as_fd()) {
            return Ok(());
        }
        // Never write into anything but a reply socket of our own kind.
        let Some(reply_to) = got
            .fds
            .first()
            .filter(|f| socket::is_message_socket(f.as_fd()))
        else {
            continue;
        };
        let request = (!got.truncated && got.fds.len() == 1)
            .then(|| serde_json::from_slice(&buf[..got.len]).ok())
            .flatten();
        let (reply, file) = match request {
            Some(request) => handle(request),
            None => (Reply::error("malformed VLC request"), None),
        };
        let fds: Vec<_> = file.iter().map(|f| f.as_fd()).collect();
        // A client that already left cannot be told.
        let _ = fdpass::send(reply_to.as_fd(), &serde_json::to_vec(&reply)?, &fds);
    }
}

#[cfg(test)]
#[path = "serve_tests.rs"]
mod tests;
