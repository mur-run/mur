//! PTY broker: how a sealed Linux agent with `processes.pty` gets terminals.
//!
//! Landlock cannot grant `/dev/ptmx` without also granting `/dev/pts`, and
//! that rule opens every same-uid terminal on the machine (spec 2026-12-06,
//! D2L Task 0). So the sandbox never gets a path to either. Instead the
//! runtime starts this helper *before* the seal, while it can still open
//! `/dev/ptmx`, and the helper hands out already-open master/slave fds over a
//! socket ([`mur_pty::Broker`]).
//!
//! Lifecycle:
//! - [`install_before_seal`] runs only when `policy.pty`. It makes a message
//!   socketpair, passes one end to `<runtime> pty-broker <fd>`, and keeps the
//!   other close-on-exec.
//! - The helper's first act is to confine itself ([`confine`]): only
//!   `/dev/ptmx` and `/dev/pts` are reachable, no TCP, plus the runtime's
//!   seccomp denylist. It prints [`READY`] only after that, so a helper that
//!   could not confine itself never serves.
//! - Bash-tool children get the client end (cloexec cleared in their
//!   `pre_exec` only) and its number in [`mur_pty::BROKER_FD_ENV`]. MCP
//!   servers and every other child never do.
//! - The helper exits when the last holder of the client end is gone.
//!
//! Start failure never blocks the agent and never falls back to a path grant:
//! PTYs are simply unavailable, and the lock file records it for
//! `mur agent doctor`.

use std::io::{self, BufRead, BufReader};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;

/// `<runtime> pty-broker <fd>` runs the helper.
pub const SUBCOMMAND: &str = "pty-broker";
/// Printed once the helper has confined itself and is about to serve.
pub const READY: &str = "mur-pty-broker-ready";

struct Installed {
    client: OwnedFd,
    _child: Child,
}

static INSTALLED: OnceLock<Installed> = OnceLock::new();

/// When `argv` names the broker subcommand, confine, serve, and exit;
/// otherwise return. Called from the supervisor entrypoint before every side
/// effect, like the ppid oracle.
pub fn exit_if_broker(argv: &[String]) {
    if argv.get(1).map(String::as_str) != Some(SUBCOMMAND) {
        return;
    }
    std::process::exit(match serve_from_argv(argv) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("pty-broker: {e}");
            1
        }
    });
}

fn serve_from_argv(argv: &[String]) -> io::Result<()> {
    let fd: RawFd = argv
        .get(2)
        .and_then(|s| s.parse().ok())
        .filter(|n| *n > 2)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "usage: pty-broker <fd>"))?;
    // SAFETY: borrowed only for the type check; a closed fd fails fstat.
    if !mur_pty::socket::is_message_socket(unsafe { BorrowedFd::borrow_raw(fd) }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("fd {fd} is not a broker socket"),
        ));
    }
    // SAFETY: the parent passed this fd to us for exactly this purpose and
    // nothing else in this process refers to it.
    let sock = unsafe { OwnedFd::from_raw_fd(fd) };
    confine()?;
    println!("{READY}");
    // Nothing else is ever printed; drop the pipe so the parent's reader
    // sees EOF instead of waiting on us.
    // SAFETY: closing our own stdout once it is no longer used.
    unsafe { libc::close(libc::STDOUT_FILENO) };
    mur_pty::Broker::new(sock, allocator()).run()
}

#[cfg(target_os = "linux")]
fn allocator() -> mur_pty::DevPtmx {
    mur_pty::DevPtmx
}

/// Outside Linux the broker is never installed; this exists so the
/// spawn/handshake path is exercised by tests on every unix.
#[cfg(not(target_os = "linux"))]
fn allocator() -> LocalAlloc {
    LocalAlloc
}

#[cfg(not(target_os = "linux"))]
struct LocalAlloc;

#[cfg(not(target_os = "linux"))]
impl mur_pty::Allocator for LocalAlloc {
    fn open(&mut self, rows: u16, cols: u16) -> io::Result<mur_pty::PtyPair> {
        mur_pty::open_local(rows, cols)
    }
    fn is_live(&self, pts: &str) -> bool {
        std::path::Path::new(pts).exists()
    }
}

/// The helper's own seal: read+write on `/dev/ptmx` and `/dev/pts` only, no
/// TCP, and the runtime's seccomp denylist. Refuses to report success unless
/// Landlock actually enforces.
#[cfg(target_os = "linux")]
fn confine() -> io::Result<()> {
    super::linux::confine_pty_broker().map_err(|e| io::Error::other(format!("{e:#}")))
}

#[cfg(not(target_os = "linux"))]
fn confine() -> io::Result<()> {
    Ok(())
}

/// Spawn `cmd` as the helper with `broker_end` and wait for its handshake.
/// Returns the child once it has printed [`READY`].
pub fn spawn(mut cmd: Command, broker_end: OwnedFd) -> io::Result<Child> {
    let raw = broker_end.as_raw_fd();
    cmd.arg(SUBCOMMAND)
        .arg(raw.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: fcntl is async-signal-safe; it touches only the forked child's
    // copy of the fd table, so the parent's end stays close-on-exec.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(move || clear_cloexec(raw));
    }
    let mut child = cmd.spawn()?;
    drop(broker_end);
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        return Err(io::Error::other("pty broker: stdout missing"));
    };
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            let _ = child.kill();
            let status = child.wait()?;
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("pty broker exited before its handshake ({status})"),
            ));
        }
        // Tail match: a test harness re-exec may print on the same line.
        if line.trim_end().ends_with(READY) {
            return Ok(child);
        }
    }
}

fn clear_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: plain fcntl on an fd the caller names.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Start the broker when the policy grants `pty`. Must run before the seal:
/// a helper spawned afterwards inherits the Landlock domain and cannot open
/// `/dev/ptmx` either. Returns whether a broker is now serving; `false`
/// never blocks startup.
pub fn install_before_seal(pty: bool) -> bool {
    if !pty {
        return false;
    }
    match start(std::env::current_exe().map(Command::new)) {
        Ok(installed) => INSTALLED.set(installed).is_ok(),
        Err(e) => {
            tracing::warn!(error = %e, "pty broker failed to start; PTYs unavailable to this agent");
            false
        }
    }
}

fn start(cmd: io::Result<Command>) -> io::Result<Installed> {
    let (broker_end, client) = mur_pty::socket::message_pair()?;
    let child = spawn(cmd?, broker_end)?;
    Ok(Installed {
        client,
        _child: child,
    })
}

/// The client end bash-tool children inherit, when a broker is serving.
pub fn client_fd() -> Option<RawFd> {
    INSTALLED.get().map(|i| i.client.as_raw_fd())
}

/// Hand the broker to one bash child: export the locator and keep the fd
/// open across its `exec`. A no-op without a broker.
pub fn arm_child(cmd: &mut tokio::process::Command) {
    let Some(fd) = client_fd() else {
        return;
    };
    cmd.env(mur_pty::BROKER_FD_ENV, fd.to_string());
    // SAFETY: as in `spawn`: async-signal-safe, child's fd table only.
    unsafe {
        cmd.pre_exec(move || clear_cloexec(fd));
    }
}

#[cfg(test)]
#[path = "pty_broker_tests.rs"]
mod tests;
