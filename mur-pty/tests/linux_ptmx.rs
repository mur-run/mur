//! The real `/dev/ptmx` allocator behind the broker. Linux only; the
//! platform-neutral broker behaviour is tested in `src/broker_tests.rs`.
#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd};

use mur_pty::socket::message_pair;
use mur_pty::{Allocator, Broker, Client, DevPtmx, ErrorCode, PtyError, set_window_size};

fn broker_client() -> Client {
    let (broker_end, client_end) = message_pair().unwrap();
    std::thread::spawn(move || Broker::new(broker_end, DevPtmx::default()).run());
    Client::from_fd(client_end)
}

#[test]
fn broker_pair_is_a_working_terminal() {
    let pair = broker_client().open(30, 100).unwrap();
    assert!(pair.pts.starts_with("/dev/pts/"), "{}", pair.pts);
    // SAFETY: isatty only inspects the fd.
    assert_eq!(unsafe { libc::isatty(pair.slave.as_raw_fd()) }, 1);

    // SAFETY: zeroed winsize is valid; TIOCGWINSZ writes one winsize.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::ioctl(pair.slave.as_raw_fd(), libc::TIOCGWINSZ, &mut ws) },
        0
    );
    assert_eq!((ws.ws_row, ws.ws_col), (30, 100));
    set_window_size(pair.master.as_fd(), 40, 120).unwrap();

    // Canonical mode: a line typed into the master reaches the slave once the
    // newline is in.
    let mut master = std::fs::File::from(pair.master.try_clone().unwrap());
    let mut slave = std::fs::File::from(pair.slave.try_clone().unwrap());
    master.write_all(b"ping\n").unwrap();
    let mut buf = [0u8; 5];
    slave.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ping\n");
}

#[test]
fn a_pair_is_forgotten_once_both_ends_close() {
    let mut alloc = DevPtmx::default();
    let pair = alloc.open(24, 80).unwrap();
    let mut handed_out = vec![pair.pts.clone()];
    alloc.forget_closed(&mut handed_out);
    assert_eq!(handed_out.len(), 1, "forgot a live pair");
    drop(pair);
    // Retried: a parallel test may briefly own the freed number.
    let gone = (0..100).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(10));
        alloc.forget_closed(&mut handed_out);
        handed_out.is_empty()
    });
    assert!(gone, "{handed_out:?} still counted after both ends closed");
}

/// Closing the master removes `/dev/pts/N` at once, but the kernel keeps the
/// PTY allocated until the slave closes too. Kept slaves must still count.
#[test]
fn limit_counts_pairs_whose_master_closed_but_slave_is_held() {
    let (broker_end, client_end) = message_pair().unwrap();
    std::thread::spawn(move || {
        Broker::new(broker_end, DevPtmx::default())
            .with_max_open(3)
            .run()
    });
    let client = Client::from_fd(client_end);
    let mut slaves: Vec<_> = (0..3).map(|_| client.open(24, 80).unwrap().slave).collect();
    for _ in 0..3 {
        assert!(
            matches!(
                client.open(24, 80),
                Err(PtyError::Refused(ErrorCode::Limit))
            ),
            "closing masters freed slots while their slaves are still open"
        );
    }
    // Really releasing one frees its slot. Retried: a parallel test may
    // briefly own the freed number, which over-counts by design.
    slaves.pop();
    let reopened = (0..100).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(10));
        client.open(24, 80).is_ok()
    });
    assert!(reopened, "closing the slave did not free the slot");
}

/// A client can half-close the shared socket while others still hold it. No
/// request can ever arrive again, so the broker must exit, not spin on EOF.
#[test]
fn broker_exits_when_the_client_end_is_shut_down_for_writing() {
    let (broker_end, client_end) = message_pair().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(Broker::new(broker_end, DevPtmx::default()).run()));
    // SAFETY: valid socket fd, held open past the assertion below.
    assert_eq!(
        unsafe { libc::shutdown(client_end.as_raw_fd(), libc::SHUT_WR) },
        0
    );
    rx.recv_timeout(std::time::Duration::from_secs(5))
        .expect("broker kept running after SHUT_WR")
        .unwrap();
    drop(client_end);
}
