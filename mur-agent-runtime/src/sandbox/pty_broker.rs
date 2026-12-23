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
//! - The helper exits when the last holder of the client end is gone, or when
//!   any holder shuts it down for writing. It is not restarted: PTYs are then
//!   unavailable until the agent restarts. [`watch`] reaps it and lets the
//!   supervisor record that in the lock file.
//!
//! Start failure never blocks the agent and never falls back to a path grant:
//! PTYs are simply unavailable, and the lock file records it for
//! `mur agent runtime-doctor`.

use std::io::{self, Read};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// `<runtime> pty-broker <fd>` runs the helper.
pub const SUBCOMMAND: &str = "pty-broker";
/// Printed once the helper has confined itself and is about to serve.
pub const READY: &str = "mur-pty-broker-ready";
/// How long the helper may take to confine itself and print [`READY`]. The
/// runtime waits for it before the seal, so without a bound a stuck helper
/// would keep the agent from starting at all.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

struct Installed {
    client: OwnedFd,
    /// Taken by [`watch`].
    child: Mutex<Option<Child>>,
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
    // The parent reads our stdout until the handshake, so a failure before it
    // goes there: that is how the reason reaches the agent's log.
    let (sock, allocator) = prepare(argv).inspect_err(|e| println!("{e}"))?;
    println!("{READY}");
    // Nothing else is ever printed; drop the pipe so the parent's reader
    // sees EOF instead of waiting on us.
    // SAFETY: closing our own stdout once it is no longer used.
    unsafe { libc::close(libc::STDOUT_FILENO) };
    mur_pty::Broker::new(sock, allocator).run()
}

/// Everything before the handshake: take the socket named by `argv`, create the
/// allocator (it opens files the seal would refuse), confine.
fn prepare(argv: &[String]) -> io::Result<(OwnedFd, impl mur_pty::Allocator + use<>)> {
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
    let allocator = allocator();
    confine()?;
    Ok((sock, allocator))
}

#[cfg(target_os = "linux")]
fn allocator() -> mur_pty::DevPtmx {
    mur_pty::DevPtmx::default()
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
    /// Weaker than the trait asks (a held slave may not count); test-only.
    fn forget_closed(&mut self, handed_out: &mut Vec<String>) {
        handed_out.retain(|pts| std::path::Path::new(pts).exists());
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
/// Returns the child once it has printed [`READY`]; a helper that dies first,
/// or is not ready within [`HANDSHAKE_TIMEOUT`], is killed and reaped.
pub fn spawn(cmd: Command, broker_end: OwnedFd) -> io::Result<Child> {
    spawn_within(cmd, broker_end, HANDSHAKE_TIMEOUT)
}

fn spawn_within(cmd: Command, broker_end: OwnedFd, timeout: Duration) -> io::Result<Child> {
    let helper = Helper {
        subcommand: SUBCOMMAND,
        ready: READY,
        stdin: Stdio::null(),
    };
    spawn_helper(helper, cmd, broker_end, timeout)
}

/// What differs between the brokers this runtime starts before its seal.
pub(super) struct Helper {
    pub subcommand: &'static str,
    /// The handshake line.
    pub ready: &'static str,
    pub stdin: Stdio,
}

impl Helper {
    /// As [`spawn`], for this helper.
    pub(super) fn spawn(self, cmd: Command, broker_end: OwnedFd) -> io::Result<Child> {
        spawn_helper(self, cmd, broker_end, HANDSHAKE_TIMEOUT)
    }
}

fn spawn_helper(
    helper: Helper,
    mut cmd: Command,
    broker_end: OwnedFd,
    timeout: Duration,
) -> io::Result<Child> {
    let raw = broker_end.as_raw_fd();
    cmd.arg(helper.subcommand)
        .arg(raw.to_string())
        .stdin(helper.stdin)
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
    let handshake = match child.stdout.take() {
        Some(stdout) => await_ready(stdout, helper.ready, timeout),
        None => Err(io::Error::other("broker: stdout missing")),
    };
    match handshake {
        Ok(()) => Ok(child),
        Err(e) => {
            let _ = child.kill();
            let status = child.wait()?;
            Err(io::Error::new(e.kind(), format!("{e} ({status})")))
        }
    }
}

/// Read the helper's stdout until a line ends in `ready`. Uses `poll`, not
/// a reader thread: this runs before the seal, which would miss that thread.
fn await_ready(mut stdout: ChildStdout, ready: &str, timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("broker sent no handshake within {timeout:?}"),
            ));
        }
        let mut pfd = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // Rounded up, so a sub-millisecond remainder does not spin.
        let ms = i32::try_from(left.as_millis() + 1).unwrap_or(i32::MAX);
        // SAFETY: one valid pollfd, borrowed for the duration of the call.
        match unsafe { libc::poll(&mut pfd, 1, ms) } {
            0 => continue,
            n if n < 0 => {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            _ => {}
        }
        let n = match stdout.read(&mut chunk) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        seen.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&seen);
        // Tail match: a test harness re-exec may print on the same line.
        if text
            .split_inclusive('\n')
            .any(|l| l.ends_with('\n') && l.trim_end().ends_with(ready))
        {
            return Ok(());
        }
        if n == 0 {
            let reason = text.lines().rev().find(|l| !l.trim().is_empty());
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "broker exited before its handshake: {}",
                    reason.unwrap_or("no reason given").trim()
                ),
            ));
        }
    }
}

pub(super) fn clear_cloexec(fd: RawFd) -> io::Result<()> {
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
    match start(std::env::current_exe().map(helper_command)) {
        Ok(installed) => INSTALLED.set(installed).is_ok(),
        Err(e) => {
            tracing::warn!(error = %e, "pty broker failed to start; PTYs unavailable to this agent");
            false
        }
    }
}

/// The helper needs nothing from the environment, and the runtime's may hold
/// API keys, so it gets none of it.
fn helper_command(exe: std::path::PathBuf) -> Command {
    let mut cmd = Command::new(exe);
    cmd.env_clear();
    cmd
}

fn start(cmd: io::Result<Command>) -> io::Result<Installed> {
    let (broker_end, client) = mur_pty::socket::message_pair()?;
    let child = spawn(cmd?, broker_end)?;
    Ok(Installed {
        client,
        child: Mutex::new(Some(child)),
    })
}

/// Reap the broker when it exits, then call `on_exit`. A no-op without a
/// broker, or when it is already watched. Call after the seal, so the thread
/// is confined like the rest of the runtime.
pub fn watch(on_exit: impl FnOnce(ExitStatus) + Send + 'static) {
    let child = INSTALLED.get().and_then(|i| {
        i.child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    });
    if let Some(child) = child
        && let Err(e) = reap(child, on_exit)
    {
        tracing::warn!(error = %e, "cannot watch the pty broker; its exit will go unreported");
    }
}

/// A plain thread, not a tokio task: a blocking task would hold up runtime
/// shutdown, since the broker outlives everything but the process itself.
fn reap(
    mut child: Child,
    on_exit: impl FnOnce(ExitStatus) + Send + 'static,
) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("pty-broker-reap".into())
        .spawn(move || match child.wait() {
            Ok(status) => on_exit(status),
            Err(e) => tracing::warn!(error = %e, "waiting for the pty broker failed"),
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
pub(in crate::sandbox) mod tests;
