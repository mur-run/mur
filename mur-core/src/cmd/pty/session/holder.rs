//! The process behind one `mur pty start` session: owns the PTY, keeps the
//! screen, answers requests, and ends with the agent that started it.

use super::screen::Screen;
use super::{IO_TIMEOUT, MAX_REQUEST_BYTES, Op, Paths, READY, Reply, Request};
use crate::cmd::pty::{keys, open_pair, run};
use anyhow::{Context, Result, bail, ensure};
use fs2::FileExt;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

/// How long a session stays readable after its program exits, counted from
/// the last request.
const IDLE_AFTER_EXIT: Duration = Duration::from_secs(10 * 60);
/// How often the holder checks on its program.
const POLL: Duration = Duration::from_millis(50);
/// `send`s that may queue for a program that is not reading.
const QUEUED_SENDS: usize = 16;
/// Bytes per read from the PTY.
const CHUNK: usize = 4096;
/// Between SIGHUP and SIGKILL on `stop`.
const STOP_GRACE: Duration = Duration::from_millis(500);
const TOKEN_BYTES: usize = 32;
/// `$TERM` when the caller has none worth passing on.
const TERM: &str = "xterm-256color";

/// `mur pty hold`. Reports on stdout, once: [`READY`], or what went wrong.
pub fn main(name: &str, rows: u16, cols: u16, cmd: &[String]) -> Result<i32> {
    let holder = match Holder::open(name, rows, cols, cmd) {
        Ok(h) => h,
        Err(e) => {
            println!("{e:#}");
            return Ok(1);
        }
    };
    println!("{READY}");
    detach_stdout()?;
    holder.serve();
    Ok(0)
}

/// `start` reads our stdout to the end, so let go of it.
fn detach_stdout() -> Result<()> {
    let null = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
    // SAFETY: both fds are open; dup2 replaces fd 1 atomically.
    let rc = unsafe { libc::dup2(null.as_raw_fd(), libc::STDOUT_FILENO) };
    ensure!(rc >= 0, std::io::Error::last_os_error());
    Ok(())
}

struct Holder {
    paths: Paths,
    token: String,
    listener: UnixListener,
    lifeline: Option<OwnedFd>,
    master: OwnedFd,
    input: mpsc::SyncSender<Vec<u8>>,
    screen: Arc<Mutex<Screen>>,
    child: Child,
    command: String,
    exited: Option<i32>,
    /// Held for our whole life, so a taken lock means a live session.
    _lock: std::fs::File,
}

impl Holder {
    fn open(name: &str, rows: u16, cols: u16, cmd: &[String]) -> Result<Self> {
        let paths = super::paths(name)?;
        super::ensure_dir()?;
        let lifeline = lifeline()?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&paths.lock)?;
        if lock.try_lock_exclusive().is_err() {
            bail!("a session named {name} is already open (`mur pty stop {name}` ends it)");
        }
        // Ours now, so whatever is left belongs to a holder that was killed.
        remove_files(&paths);

        let pair = open_pair(rows, cols)?;
        // Out of the bash call's process group, which is killed when that
        // call ends. After `open_pair`: a session leader without a terminal
        // could otherwise be given this one.
        // SAFETY: no preconditions; fails only for a group leader.
        if unsafe { libc::setsid() } < 0 {
            return Err(std::io::Error::last_os_error()).context("setsid");
        }
        let (program, args) = cmd.split_first().context("no program to run")?;
        let mut command = Command::new(program);
        command.args(args);
        if std::env::var_os("TERM").is_none_or(|t| t.is_empty() || t == "dumb") {
            command.env("TERM", TERM);
        }

        let token = new_token()?;
        let ready = (|| {
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&paths.token)?
                .write_all(token.as_bytes())?;
            let listener = UnixListener::bind(&paths.sock)
                .with_context(|| format!("listen on {}", paths.sock.display()))?;
            listener.set_nonblocking(true)?;
            let child = run::spawn_command_on(&pair.slave, command)?;
            Ok::<_, anyhow::Error>((listener, child))
        })();
        let (listener, child) = ready.inspect_err(|_| remove_files(&paths))?;

        let mur_pty::PtyPair { master, slave, .. } = pair;
        // Only the program holds it now, so its end shows as a hangup.
        drop(slave);
        let (input, queued) = mpsc::sync_channel::<Vec<u8>>(QUEUED_SENDS);
        let mut typed = std::fs::File::from(master.try_clone()?);
        std::thread::spawn(move || {
            while let Ok(bytes) = queued.recv() {
                if typed.write_all(&bytes).is_err() {
                    break;
                }
            }
        });
        let screen = Arc::new(Mutex::new(Screen::new(rows, cols)));
        let output = std::fs::File::from(master.try_clone()?);
        read_into(output, screen.clone(), input.clone());
        Ok(Self {
            paths,
            token,
            listener,
            lifeline,
            master,
            input,
            screen,
            child,
            command: cmd.join(" "),
            exited: None,
            _lock: lock,
        })
    }

    /// Until `stop`, the agent's end, or a long quiet after the program's.
    fn serve(mut self) {
        let mut last_used = Instant::now();
        loop {
            if self.agent_gone_after_waiting() {
                break;
            }
            if self.exited.is_none()
                && let Ok(Some(status)) = self.child.try_wait()
            {
                self.exited = Some(run::exit_code(status));
                last_used = Instant::now();
            }
            match self.listener.accept() {
                Ok((sock, _)) => {
                    last_used = Instant::now();
                    if self.answer(sock) {
                        return;
                    }
                }
                Err(_) if self.exited.is_some() && last_used.elapsed() > IDLE_AFTER_EXIT => break,
                Err(_) => {}
            }
        }
        self.end();
    }

    /// Sleep until a request, [`POLL`], or the lifeline's hangup, and say
    /// whether it was the hangup. Nothing is ever written to the lifeline, so
    /// any event on it means the runtime is gone.
    fn agent_gone_after_waiting(&self) -> bool {
        let watch = |fd: RawFd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // poll(2) skips a negative fd.
        let line = self.lifeline.as_ref().map_or(-1, AsRawFd::as_raw_fd);
        let mut fds = [watch(self.listener.as_raw_fd()), watch(line)];
        // SAFETY: `fds` is a live array of the length given.
        let n = unsafe {
            libc::poll(
                fds.as_mut_ptr(),
                fds.len() as libc::nfds_t,
                POLL.as_millis() as libc::c_int,
            )
        };
        n > 0 && fds[1].revents != 0
    }

    /// Serve one connection. True when it was a `stop`, already carried out.
    fn answer(&mut self, mut sock: UnixStream) -> bool {
        // An accepted socket inherits non-blocking mode on macOS.
        let set = sock
            .set_nonblocking(false)
            .and_then(|()| sock.set_read_timeout(Some(IO_TIMEOUT)))
            .and_then(|()| sock.set_write_timeout(Some(IO_TIMEOUT)));
        let Ok(body) = set.and_then(|()| read_request(&sock)) else {
            return false;
        };
        let mut stopped = false;
        let reply = match serde_json::from_slice::<Request>(&body) {
            Ok(r) if same(r.token.as_bytes(), self.token.as_bytes()) => {
                stopped = matches!(r.op, Op::Stop);
                self.perform(r.op)
            }
            _ => Err(anyhow::anyhow!("refused")),
        }
        .unwrap_or_else(|e| Reply {
            error: Some(format!("{e:#}")),
            ..Reply::default()
        });
        if let Ok(bytes) = serde_json::to_vec(&reply) {
            let _ = sock.write_all(&bytes);
        }
        stopped
    }

    fn perform(&mut self, op: Op) -> Result<Reply> {
        let mut reply = Reply {
            exited: self.exited,
            ..Reply::default()
        };
        match op {
            Op::Send { keys, literal } => {
                ensure!(self.exited.is_none(), "the program has exited");
                let app_cursor = lock(&self.screen).application_cursor();
                self.input
                    .try_send(keys::encode(&keys, literal, app_cursor))
                    .map_err(|_| anyhow::anyhow!("the program is not reading its input"))?;
            }
            Op::Screen => reply.text = lock(&self.screen).text(),
            Op::Raw => {
                use base64::Engine;
                let mut s = lock(&self.screen);
                let (bytes, truncated) = s.raw();
                reply.bytes = base64::engine::general_purpose::STANDARD.encode(bytes);
                reply.truncated = truncated;
            }
            Op::Status => reply.text = self.command.clone(),
            Op::Stop => self.end(),
        }
        Ok(reply)
    }

    /// End the program and remove the session's files.
    fn end(&mut self) {
        // Asked before the hangup: once the shell is gone the kernel forgets
        // the foreground job, and one that ignores SIGHUP would be missed.
        let foreground = self.foreground();
        self.signal(foreground, libc::SIGHUP);
        let give_up = Instant::now() + STOP_GRACE;
        while self.exited.is_none() && Instant::now() < give_up {
            match self.child.try_wait() {
                Ok(Some(s)) => self.exited = Some(run::exit_code(s)),
                _ => std::thread::sleep(POLL),
            }
        }
        self.signal(foreground, libc::SIGKILL);
        remove_files(&self.paths);
        // Closing the master as we exit hangs up on whatever is left.
    }

    /// The terminal's foreground job, which a shell puts in its own group.
    fn foreground(&self) -> libc::pid_t {
        // SAFETY: tcgetpgrp on a PTY master we own.
        unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) }
    }

    /// Signal the program's group and the `foreground` one.
    fn signal(&self, foreground: libc::pid_t, sig: libc::c_int) {
        // Once reaped, the pid may belong to someone else.
        let leader = match self.exited {
            None => self.child.id() as libc::pid_t,
            Some(_) => 0,
        };
        for group in [foreground, leader] {
            if group > 1 {
                // SAFETY: plain signal to a group on our own terminal.
                unsafe { libc::killpg(group, sig) };
            }
        }
    }
}

/// Read one request, up to its newline. The end of the stream ends it too,
/// for a client from before the newline, but is not what to rely on: macOS
/// sometimes does not wake a blocked read when the peer shuts down (#3243).
fn read_request(sock: &UnixStream) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    // One more than the largest request, for its newline.
    BufReader::new(sock.take(MAX_REQUEST_BYTES + 1)).read_until(b'\n', &mut body)?;
    Ok(body)
}

fn read_into(
    mut master: std::fs::File,
    screen: Arc<Mutex<Screen>>,
    input: mpsc::SyncSender<Vec<u8>>,
) {
    std::thread::spawn(move || {
        let mut buf = [0u8; CHUNK];
        // Linux reports a closed slave as EIO, macOS as 0 bytes or EIO.
        while let Ok(n) = master.read(&mut buf)
            && n > 0
        {
            let answers = lock(&screen).feed(&buf[..n]);
            if !answers.is_empty() {
                // Never block here: a full queue means nobody is reading.
                let _ = input.try_send(answers);
            }
        }
    });
}

fn lock(screen: &Mutex<Screen>) -> MutexGuard<'_, Screen> {
    screen.lock().unwrap_or_else(PoisonError::into_inner)
}

fn remove_files(paths: &Paths) {
    // The lock file stays: removing it would let two holders lock one name.
    let _ = std::fs::remove_file(&paths.sock);
    let _ = std::fs::remove_file(&paths.token);
}

fn new_token() -> Result<String> {
    let mut bytes = [0u8; TOKEN_BYTES];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("no random bytes: {e}"))?;
    Ok(hex::encode(bytes))
}

/// Equality that takes as long for a near miss as for a wild guess.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

/// The runtime's lifeline, or `None` outside an agent. An agent whose
/// lifeline did not reach us gets an error, not a session nothing would end.
fn lifeline() -> Result<Option<OwnedFd>> {
    let Ok(raw) = std::env::var(mur_pty::LIFELINE_FD_ENV) else {
        return Ok(None);
    };
    let duplicate = || {
        let fd: RawFd = raw.trim().parse().ok().filter(|n| *n >= 0)?;
        // SAFETY: zeroed is a valid `stat`; fstat fails on a closed fd.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 || st.st_mode & libc::S_IFMT != libc::S_IFIFO {
            return None;
        }
        // SAFETY: fstat just showed the fd is open.
        unsafe { BorrowedFd::borrow_raw(fd) }
            .try_clone_to_owned()
            .ok()
    };
    duplicate().map(Some).with_context(|| {
        format!(
            "{}={raw} is not open here, so the session could outlive its agent. \
             Something between the agent's shell and `mur` closed it; run \
             `mur pty start` from the shell directly",
            mur_pty::LIFELINE_FD_ENV
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Shutdown;

    /// Fails a read that waits for more than it was sent.
    const STALLED: Duration = Duration::from_secs(1);

    fn connected() -> (UnixStream, UnixStream) {
        let (client, server) = UnixStream::pair().unwrap();
        server.set_read_timeout(Some(STALLED)).unwrap();
        (client, server)
    }

    #[test]
    fn a_newline_ends_a_request_while_the_client_keeps_writing_open() {
        let (mut client, server) = connected();
        client.write_all(b"{}\n").unwrap();
        assert_eq!(read_request(&server).unwrap(), b"{}\n");
    }

    #[test]
    fn the_end_of_the_stream_still_ends_a_request() {
        let (mut client, server) = connected();
        client.write_all(b"{}").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        assert_eq!(read_request(&server).unwrap(), b"{}");
    }

    #[test]
    fn the_largest_request_is_read_with_its_newline_and_no_further() {
        let (mut client, server) = connected();
        let largest = MAX_REQUEST_BYTES as usize;
        let writer = std::thread::spawn(move || {
            let mut sent = vec![b'x'; largest];
            sent.push(b'\n');
            client.write_all(&sent).unwrap();
            // An endless line is cut off, not collected.
            sent.pop();
            sent.extend_from_slice(b"xx");
            client.write_all(&sent).unwrap();
            client
        });
        let body = read_request(&server).unwrap();
        assert_eq!((body.len(), body.last()), (largest + 1, Some(&b'\n')));
        assert_eq!(read_request(&server).unwrap().len(), largest + 1);
        writer.join().unwrap();
    }
}
