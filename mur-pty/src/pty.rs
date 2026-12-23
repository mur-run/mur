//! A PTY pair and the in-process allocator.

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

/// Both ends of one pseudo-terminal. Dropping it closes both.
#[derive(Debug)]
pub struct PtyPair {
    pub master: OwnedFd,
    pub slave: OwnedFd,
    /// Device path of the slave, e.g. `/dev/pts/7` or `/dev/ttys003`.
    pub pts: String,
}

/// Allocate a pair in this process with `openpty(3)`.
///
/// This is the macOS path (D2 grants it to an agent with `processes.pty`).
/// Under a Linux sandbox it fails with `EACCES`; use the broker there.
pub fn open_local(rows: u16, cols: u16) -> io::Result<PtyPair> {
    let mut master: RawFd = -1;
    let mut slave: RawFd = -1;
    let mut ws = winsize(rows, cols);
    // SAFETY: out-params are valid; name and termios are null (not wanted).
    // `winp` is `*const winsize` on glibc/musl but `*mut winsize` on Apple, so
    // pass a raw `*mut` (coerces to both) rather than a reference, which trips
    // `clippy::unnecessary_mut_passed` on Linux only.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut ws,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openpty succeeded; both fds are fresh and ours.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    crate::socket::set_cloexec(master.as_raw_fd())?;
    crate::socket::set_cloexec(slave.as_raw_fd())?;
    let pts = tty_name(slave.as_fd())?;
    Ok(PtyPair { master, slave, pts })
}

/// Set the terminal size seen by programs on the slave.
pub fn set_window_size(fd: BorrowedFd<'_>, rows: u16, cols: u16) -> io::Result<()> {
    let ws = winsize(rows, cols);
    // SAFETY: TIOCSWINSZ reads one winsize from the pointer.
    if unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCSWINSZ, &ws) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn winsize(rows: u16, cols: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

fn tty_name(fd: BorrowedFd<'_>) -> io::Result<String> {
    let mut buf = [0 as libc::c_char; 128];
    // SAFETY: buffer and its length are valid; ttyname_r NUL-terminates on 0.
    let rc = unsafe { libc::ttyname_r(fd.as_raw_fd(), buf.as_mut_ptr(), buf.len()) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    // SAFETY: NUL-terminated on success.
    Ok(unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned())
}

#[cfg(target_os = "linux")]
const OPEN_FLAGS: libc::c_int = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;

#[cfg(target_os = "linux")]
fn open_master() -> io::Result<OwnedFd> {
    // SAFETY: plain syscall wrapper.
    let m = unsafe { libc::posix_openpt(OPEN_FLAGS) };
    if m < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: posix_openpt succeeded; the fd is ours.
    Ok(unsafe { OwnedFd::from_raw_fd(m) })
}

/// Which of `numbers` the kernel has released, i.e. both ends are closed.
///
/// Nothing reports this directly, but a new PTY always gets the lowest free
/// number. So open masters, holding each, until the numbers reach the highest
/// one asked about: those we were given were free, those skipped are in use.
/// All masters close on return. At most `max_opens` are opened; numbers not
/// reached by then, or because opening failed, are not reported, which keeps
/// them counted.
#[cfg(target_os = "linux")]
pub(crate) fn released_numbers(numbers: &[u32], max_opens: usize) -> Vec<u32> {
    released_numbers_from(numbers, max_opens, || {
        let master = open_master().ok()?;
        let mut n: libc::c_uint = 0;
        // SAFETY: TIOCGPTN writes one unsigned int.
        let rc = unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCGPTN, &mut n) };
        (rc == 0).then_some((master, n))
    })
}

/// [`released_numbers`] over any source of numbered masters.
#[cfg(target_os = "linux")]
pub(crate) fn released_numbers_from<M>(
    numbers: &[u32],
    max_opens: usize,
    mut open: impl FnMut() -> Option<(M, u32)>,
) -> Vec<u32> {
    let mut released = Vec::new();
    let Some(&highest) = numbers.iter().max() else {
        return released;
    };
    let mut held = Vec::new();
    for _ in 0..max_opens {
        let Some((master, n)) = open() else {
            break;
        };
        if numbers.contains(&n) {
            released.push(n);
        }
        if n >= highest {
            break;
        }
        held.push(master);
    }
    released
}

/// Linux: allocate from `/dev/ptmx` and open the slave of that master only.
#[cfg(target_os = "linux")]
pub(crate) fn open_ptmx(rows: u16, cols: u16) -> io::Result<PtyPair> {
    let master = open_master()?;
    let m = master.as_raw_fd();
    // SAFETY: valid master fd.
    if unsafe { libc::grantpt(m) } != 0 || unsafe { libc::unlockpt(m) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let pts = pts_name(master.as_fd())?;
    // TIOCGPTPEER (4.13+) opens the peer of *this* master without a path
    // lookup; older kernels fall back to the name the master itself reports.
    // SAFETY: plain ioctl on our master.
    let s = unsafe { libc::ioctl(m, libc::TIOCGPTPEER, OPEN_FLAGS) };
    let slave = if s >= 0 {
        // SAFETY: the ioctl returned a fresh fd.
        unsafe { OwnedFd::from_raw_fd(s) }
    } else {
        let path = std::ffi::CString::new(pts.clone())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        // SAFETY: NUL-terminated path from ptsname_r.
        let s = unsafe { libc::open(path.as_ptr(), OPEN_FLAGS) };
        if s < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: open succeeded.
        unsafe { OwnedFd::from_raw_fd(s) }
    };
    set_window_size(master.as_fd(), rows, cols)?;
    Ok(PtyPair { master, slave, pts })
}

#[cfg(target_os = "linux")]
fn pts_name(master: BorrowedFd<'_>) -> io::Result<String> {
    let mut buf = [0 as libc::c_char; 128];
    // SAFETY: buffer and length are valid.
    let rc = unsafe { libc::ptsname_r(master.as_raw_fd(), buf.as_mut_ptr(), buf.len()) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    // SAFETY: NUL-terminated on success.
    Ok(unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned())
}
