//! `mur pty run`: one program, one fresh PTY, one transcript.
//!
//! The child does `setsid`, makes the slave its controlling terminal
//! (`TIOCSCTTY`), and puts it on 0/1/2 before `exec`, all in this process's
//! sandbox (broker invariant 2). The parent types `input` into the master
//! and copies everything the program prints to `out`.

use anyhow::{Context, Result};
use mur_common::hitl::tool_tier::pty::SEND_SEEN_ENV;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Exit code when the program outlived `--timeout`, as `timeout(1)` uses.
pub const TIMEOUT_EXIT: i32 = 124;
/// How long to keep reading after the program exits, measured from the exit:
/// a descendant that still holds the slave (and keeps writing) would
/// otherwise keep the transcript open forever.
pub const DRAIN_AFTER_EXIT: Duration = Duration::from_millis(500);
/// How often the parent checks whether the program has exited or is past
/// its deadline, however much output is flowing.
const POLL: Duration = Duration::from_millis(20);
/// Chunks the reader may queue ahead of `out`. When full, the reader stops
/// reading, the PTY's kernel buffer fills, and the program blocks on write:
/// memory stays bounded at this many [`CHUNK`]s.
const QUEUED_CHUNKS: usize = 16;
/// Bytes per read from the master.
const CHUNK: usize = 4096;
/// Most bytes copied to `out` between two exit/deadline checks.
const TICK_BYTES: usize = QUEUED_CHUNKS * CHUNK;
/// Shell convention for a signal death: 128 + signal number.
const SIGNAL_EXIT_BASE: i32 = 128;

pub fn run(
    pair: mur_pty::PtyPair,
    cmd: &[String],
    input: &[u8],
    timeout: Duration,
    out: &mut dyn Write,
) -> Result<i32> {
    let mur_pty::PtyPair { master, slave, .. } = pair;
    let (program, args) = cmd.split_first().context("no program to run")?;
    let mut child = spawn_on(&slave, program, args)?;
    // Only the child may hold the slave now, so the master sees hangup
    // when the program (and anything it left behind) is gone.
    drop(slave);

    let chunks = reader(&master)?;
    if !input.is_empty() {
        writer(&master, input.to_vec())?;
    }

    let deadline = Instant::now() + timeout;
    let status = loop {
        let tick = (Instant::now() + POLL).min(deadline);
        if copy(&chunks, out, tick, TICK_BYTES)? == Reader::Gone {
            // Nothing left to wait on; don't spin until the exit shows up.
            std::thread::sleep(tick.saturating_duration_since(Instant::now()));
        }
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if Instant::now() >= deadline {
            // The child leads its own session, so its pid is the group id.
            // SAFETY: plain signal to a group we created.
            unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
            reap_killed(&mut child, &chunks, out)?;
            break None;
        }
    };
    // Absolute: a chunk arriving does not extend it.
    copy(&chunks, out, Instant::now() + DRAIN_AFTER_EXIT, usize::MAX)?;
    out.flush()?;
    Ok(match status {
        None => {
            eprintln!("mur pty run: killed after {timeout:?}");
            TIMEOUT_EXIT
        }
        Some(s) => exit_code(s),
    })
}

/// Reap a killed program while still reading its terminal. On macOS an exiting
/// session leader waits for its terminal's output to drain, so a plain
/// `wait()` here, with the reader stuck on a full queue, never returns.
/// Bounded: past [`DRAIN_AFTER_EXIT`] the caller returns anyway, which closes
/// the master and lets the program finish exiting.
fn reap_killed(
    child: &mut std::process::Child,
    chunks: &mpsc::Receiver<Vec<u8>>,
    out: &mut dyn Write,
) -> Result<()> {
    let give_up = Instant::now() + DRAIN_AFTER_EXIT;
    while child.try_wait()?.is_none() && Instant::now() < give_up {
        let tick = (Instant::now() + POLL).min(give_up);
        if copy(chunks, out, tick, TICK_BYTES)? == Reader::Gone {
            std::thread::sleep(tick.saturating_duration_since(Instant::now()));
        }
    }
    Ok(())
}

pub(super) fn exit_code(s: ExitStatus) -> i32 {
    s.code()
        .or_else(|| s.signal().map(|n| SIGNAL_EXIT_BASE + n))
        .unwrap_or(1)
}

fn spawn_on(slave: &OwnedFd, program: &str, args: &[String]) -> Result<std::process::Child> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    spawn_command_on(slave, cmd)
}

/// Start `cmd` as the leader of a new session with `slave` as its
/// controlling terminal and stdio.
pub(super) fn spawn_command_on(slave: &OwnedFd, mut cmd: Command) -> Result<std::process::Child> {
    let fd = slave.as_raw_fd();
    let program = cmd.get_program().to_string_lossy().into_owned();
    // About the call that started us, not about the program.
    cmd.env_remove(SEND_SEEN_ENV);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // `TIOCSCTTY`'s type differs by platform (u64 on glibc, c_ulong
            // on Apple, c_int on musl); `as _` adapts to each.
            #[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
            if libc::ioctl(fd, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            for target in 0..=2 {
                if libc::dup2(fd, target) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    cmd.spawn().with_context(|| format!("run {program}"))
}

/// Copy everything the program prints into a channel until hangup.
/// The channel is bounded ([`QUEUED_CHUNKS`]), so a slow `out` throttles
/// the program instead of growing the queue. Once the receiver is dropped
/// the next send fails and the thread ends.
fn reader(master: &OwnedFd) -> Result<mpsc::Receiver<Vec<u8>>> {
    let mut file = std::fs::File::from(master.try_clone()?);
    let (tx, rx) = mpsc::sync_channel(QUEUED_CHUNKS);
    std::thread::spawn(move || {
        let mut buf = [0u8; CHUNK];
        // Linux reports a closed slave as EIO, macOS as 0 bytes or EIO.
        while let Ok(n) = file.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    Ok(rx)
}

/// Type `input` on its own thread, so a program that never reads cannot
/// block the transcript.
fn writer(master: &OwnedFd, input: Vec<u8>) -> Result<()> {
    let mut file = std::fs::File::from(master.try_clone()?);
    std::thread::spawn(move || {
        let _ = file.write_all(&input);
        let _ = file.flush();
    });
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Reader {
    /// May still send.
    Open,
    /// Hung up: the slave is closed everywhere, or the read failed.
    Gone,
}

/// Copy chunks to `out` until `until` passes, `budget` bytes have been
/// copied, or the reader hangs up — whichever is first. Both bounds are
/// absolute, so neither a steady stream nor a slow `out` can hold the
/// caller past `until` by more than one chunk's write.
fn copy(
    rx: &mpsc::Receiver<Vec<u8>>,
    out: &mut dyn Write,
    until: Instant,
    budget: usize,
) -> Result<Reader> {
    let mut copied = 0usize;
    while copied < budget {
        let left = until.saturating_duration_since(Instant::now());
        let next = if left.is_zero() {
            rx.try_recv()
                .map_err(|e| matches!(e, mpsc::TryRecvError::Disconnected))
        } else {
            rx.recv_timeout(left)
                .map_err(|e| matches!(e, mpsc::RecvTimeoutError::Disconnected))
        };
        match next {
            Ok(chunk) => {
                out.write_all(&chunk)?;
                copied += chunk.len();
            }
            Err(true) => return Ok(Reader::Gone),
            Err(false) => return Ok(Reader::Open),
        }
        if left.is_zero() {
            // Past `until`: take only what was already queued, one chunk.
            return Ok(Reader::Open);
        }
    }
    Ok(Reader::Open)
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
