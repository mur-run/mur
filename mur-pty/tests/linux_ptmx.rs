//! The real `/dev/ptmx` allocator behind the broker. Linux only; the
//! platform-neutral broker behaviour is tested in `src/broker_tests.rs`.
#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd};

use mur_pty::socket::message_pair;
use mur_pty::{Allocator, Broker, Client, DevPtmx, set_window_size};

fn broker_client() -> Client {
    let (broker_end, client_end) = message_pair().unwrap();
    std::thread::spawn(move || Broker::new(broker_end, DevPtmx).run());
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
fn devpts_entry_disappears_once_both_ends_close() {
    let pair = DevPtmx.open(24, 80).unwrap();
    let pts = pair.pts.clone();
    assert!(DevPtmx.is_live(&pts));
    drop(pair);
    // devpts removes the node on last close; give the kernel a moment.
    let gone = (0..50).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(10));
        !DevPtmx.is_live(&pts)
    });
    assert!(gone, "{pts} still present after both ends closed");
}
