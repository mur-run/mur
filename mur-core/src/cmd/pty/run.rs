//! `mur pty run`: one program, one fresh PTY, one transcript.
//!
//! The child does `setsid`, makes the slave its controlling terminal
//! (`TIOCSCTTY`), and puts it on 0/1/2 before `exec`, all in this process's
//! sandbox (broker invariant 2). The parent types `input` into the master
//! and copies everything the program prints to `out`.

use anyhow::{Context, Result};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Exit code when the program outlived `--timeout`, as `timeout(1)` uses.
pub const TIMEOUT_EXIT: i32 = 124;
/// How long to keep reading after the program exits: a grandchild that
/// still holds the slave would otherwise keep the transcript open forever.
pub const DRAIN_AFTER_EXIT: Duration = Duration::from_millis(500);
/// How often the parent checks whether the program has exited.
const POLL: Duration = Duration::from_millis(20);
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

    let started = Instant::now();
    let status = loop {
        drain(&chunks, out, Duration::ZERO)?;
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if started.elapsed() >= timeout {
            // The child leads its own session, so its pid is the group id.
            // SAFETY: plain signal to a group we created.
            unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(POLL);
    };
    drain(&chunks, out, DRAIN_AFTER_EXIT)?;
    out.flush()?;
    Ok(match status {
        None => {
            eprintln!("mur pty run: killed after {timeout:?}");
            TIMEOUT_EXIT
        }
        Some(s) => exit_code(s),
    })
}

fn exit_code(s: ExitStatus) -> i32 {
    s.code()
        .or_else(|| s.signal().map(|n| SIGNAL_EXIT_BASE + n))
        .unwrap_or(1)
}

fn spawn_on(slave: &OwnedFd, program: &str, args: &[String]) -> Result<std::process::Child> {
    let fd = slave.as_raw_fd();
    let mut cmd = Command::new(program);
    cmd.args(args);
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
fn reader(master: &OwnedFd) -> Result<mpsc::Receiver<Vec<u8>>> {
    let mut file = std::fs::File::from(master.try_clone()?);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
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

/// Move what has arrived to `out`; with a non-zero `wait`, keep going until
/// the reader hangs up or `wait` passes with nothing new.
fn drain(rx: &mpsc::Receiver<Vec<u8>>, out: &mut dyn Write, wait: Duration) -> Result<()> {
    loop {
        let next = if wait.is_zero() {
            rx.try_recv().ok()
        } else {
            rx.recv_timeout(wait).ok()
        };
        match next {
            Some(chunk) => out.write_all(&chunk)?,
            None => return Ok(()),
        }
    }
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
