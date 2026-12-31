//! Broker behaviour over a real socketpair, with an allocator that hands out
//! pipes so the tests also run where `openpty` is not allowed (the macOS dev
//! sandbox). The real `/dev/ptmx` allocator is covered in `tests/linux_ptmx.rs`.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use super::*;
use crate::client::Client;
use crate::error::PtyError;
use crate::socket::message_pair;

#[derive(Clone, Default)]
struct FakeAlloc {
    next: Arc<Mutex<u32>>,
    live: Arc<Mutex<HashSet<String>>>,
    fail: Arc<Mutex<bool>>,
}

impl FakeAlloc {
    fn release(&self, pts: &str) {
        self.live.lock().unwrap().remove(pts);
    }
}

pub(crate) fn pipe() -> (OwnedFd, OwnedFd) {
    let mut fds = [-1; 2];
    // SAFETY: valid two-element buffer.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: pipe succeeded.
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

impl Allocator for FakeAlloc {
    fn open(&mut self, _rows: u16, _cols: u16) -> io::Result<PtyPair> {
        if *self.fail.lock().unwrap() {
            return Err(io::Error::other("injected"));
        }
        let mut n = self.next.lock().unwrap();
        *n += 1;
        let pts = format!("/fake/{n}");
        self.live.lock().unwrap().insert(pts.clone());
        let (read, write) = pipe();
        // "master" writes, "slave" reads: enough to prove both fds work.
        Ok(PtyPair {
            master: write,
            slave: read,
            pts,
        })
    }
    fn forget_closed(&mut self, handed_out: &mut Vec<String>) {
        let live = self.live.lock().unwrap();
        handed_out.retain(|pts| live.contains(pts));
    }
}

fn spawn(alloc: FakeAlloc, max_open: usize) -> (Client, JoinHandle<io::Result<()>>) {
    let (broker_end, client_end) = message_pair().unwrap();
    let broker = Broker::new(broker_end, alloc).with_max_open(max_open);
    let handle = std::thread::spawn(move || broker.run());
    (Client::from_fd(client_end), handle)
}

/// Send a raw request and read the raw reply off a private socket.
fn raw_request(client_end: BorrowedFd<'_>, body: &[u8], extra_fds: usize) -> Option<Reply> {
    let (mine, theirs) = message_pair().unwrap();
    let extras: Vec<_> = (0..extra_fds).map(|_| pipe().0).collect();
    let mut fds = vec![theirs.as_fd()];
    fds.extend(extras.iter().map(|f| f.as_fd()));
    fdpass::send(client_end, body, &fds).unwrap();
    drop(theirs);
    drop(extras);
    crate::socket::set_recv_timeout(mine.as_fd(), std::time::Duration::from_secs(2)).unwrap();
    let mut buf = [0u8; 256];
    let r = fdpass::recv(mine.as_fd(), &mut buf).ok()?;
    if r.len == 0 {
        return None;
    }
    Some(Reply::parse(&buf[..r.len]).unwrap())
}

#[test]
fn open_hands_over_two_working_fds() {
    let (client, _h) = spawn(FakeAlloc::default(), 8);
    let pair = client.open(24, 80).unwrap();
    assert_eq!(pair.pts, "/fake/1");
    let mut w = std::fs::File::from(pair.master);
    let mut r = std::fs::File::from(pair.slave);
    w.write_all(b"hi").unwrap();
    drop(w);
    let mut got = String::new();
    r.read_to_string(&mut got).unwrap();
    assert_eq!(got, "hi");
}

#[test]
fn limit_counts_live_pairs_and_frees_on_release() {
    let alloc = FakeAlloc::default();
    let (client, _h) = spawn(alloc.clone(), 2);
    let a = client.open(24, 80).unwrap();
    let _b = client.open(24, 80).unwrap();
    assert!(matches!(
        client.open(24, 80),
        Err(PtyError::Refused(ErrorCode::Limit))
    ));
    alloc.release(&a.pts);
    assert_eq!(client.open(24, 80).unwrap().pts, "/fake/3");
}

#[test]
fn allocation_failure_is_io_and_broker_keeps_serving() {
    let alloc = FakeAlloc::default();
    let (client, _h) = spawn(alloc.clone(), 8);
    *alloc.fail.lock().unwrap() = true;
    assert!(matches!(
        client.open(24, 80),
        Err(PtyError::Refused(ErrorCode::Io))
    ));
    *alloc.fail.lock().unwrap() = false;
    assert!(client.open(24, 80).is_ok());
}

#[test]
fn malformed_requests_get_bad_request_and_loop_continues() {
    let (end, client_end) = message_pair().unwrap();
    let _h = std::thread::spawn(move || Broker::new(end, FakeAlloc::default()).run());
    let bad = Some(Reply::Refused(ErrorCode::BadRequest));
    let c = client_end.as_fd();
    assert_eq!(raw_request(c, b"not json", 0), bad);
    assert_eq!(
        raw_request(c, br#"{"v":1,"op":"exec","rows":1,"cols":1}"#, 0),
        bad
    );
    let path = br#"{"v":1,"op":"open","rows":24,"cols":80,"path":"/dev/pts/0"}"#;
    assert_eq!(raw_request(c, path, 0), bad);
    let good = br#"{"v":1,"op":"open","rows":24,"cols":80}"#;
    assert_eq!(raw_request(c, good, 1), bad, "two passed fds");
    let oversized = vec![b' '; MAX_MESSAGE_BYTES + 64];
    assert_eq!(raw_request(c, &oversized, 0), bad);
    assert!(matches!(
        raw_request(c, good, 0),
        Some(Reply::Opened { .. })
    ));
}

#[test]
fn message_without_reply_socket_is_dropped_silently() {
    let (end, client_end) = message_pair().unwrap();
    let _h = std::thread::spawn(move || Broker::new(end, FakeAlloc::default()).run());
    let good = br#"{"v":1,"op":"open","rows":24,"cols":80}"#;
    fdpass::send(client_end.as_fd(), good, &[]).unwrap();
    // A pipe in the reply slot is not a socket: the broker must not write it.
    let (read, write) = pipe();
    fdpass::send(client_end.as_fd(), good, &[write.as_fd()]).unwrap();
    drop(write);
    let mut got = Vec::new();
    std::fs::File::from(read).read_to_end(&mut got).unwrap();
    assert!(got.is_empty(), "broker wrote into a non-socket fd");
    let client = Client::from_fd(client_end);
    assert!(client.open(24, 80).is_ok(), "broker still serving");
}

fn assert_exits(broker: JoinHandle<io::Result<()>>) {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(broker.join()).unwrap());
    let joined = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("broker did not exit on EOF");
    assert!(joined.unwrap().is_ok());
}

#[test]
fn broker_exits_when_every_client_end_is_closed() {
    let (client, handle) = spawn(FakeAlloc::default(), 8);
    drop(client);
    assert_exits(handle);
}

/// Regression: macOS does not wake a receive that is already waiting when the
/// last client closes, so the broker outlived every client.
#[test]
fn broker_exits_when_the_client_leaves_while_it_waits() {
    let (client, handle) = spawn(FakeAlloc::default(), 8);
    client.open(24, 80).unwrap();
    // Give the broker time to get back into its receive.
    std::thread::sleep(std::time::Duration::from_millis(300));
    drop(client);
    assert_exits(handle);
}

/// The idle check only looks for clients: one that asks for nothing for longer
/// than that is still served.
#[cfg(not(target_os = "linux"))]
#[test]
fn a_client_that_stays_idle_past_the_check_is_still_served() {
    let (client, handle) = spawn(FakeAlloc::default(), 8);
    client.open(24, 80).unwrap();
    std::thread::sleep(IDLE_CHECK + std::time::Duration::from_millis(300));
    assert!(client.open(24, 80).is_ok());
    drop(client);
    assert_exits(handle);
}

#[test]
fn client_reports_a_broker_that_never_answers() {
    // The "broker" end is held but never read: no reply socket ever answers,
    // and dropping our copy of the reply end makes that an EOF, not a hang.
    let (broker_end, client_end) = message_pair().unwrap();
    let client = Client::from_fd(client_end);
    let started = std::time::Instant::now();
    let err = client.open(24, 80).unwrap_err();
    assert!(matches!(err, PtyError::Unavailable(_)), "{err:?}");
    assert!(started.elapsed() <= crate::REPLY_TIMEOUT + std::time::Duration::from_secs(1));
    drop(broker_end);
}

#[test]
fn locator_rejects_garbage_closed_and_non_socket_fds() {
    for raw in ["", "abc", "-1", "99999"] {
        assert!(
            matches!(Client::from_locator(raw), Err(PtyError::Unavailable(_))),
            "{raw}"
        );
    }
    let (read, _write) = pipe();
    let n = read.as_raw_fd().to_string();
    assert!(matches!(
        Client::from_locator(&n),
        Err(PtyError::Unavailable(_))
    ));
    let (_b, c) = message_pair().unwrap();
    assert!(Client::from_locator(&c.as_raw_fd().to_string()).is_ok());
}
