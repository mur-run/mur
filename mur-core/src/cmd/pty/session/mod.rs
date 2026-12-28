//! `mur pty start/send/capture/wait/list/stop`: a PTY that stays open between
//! commands.
//!
//! `start` leaves a holder process behind ([`holder`]) that owns the PTY and
//! answers one line of JSON per connection on `$TMPDIR/mur-pty/<name>.sock`.
//! Any process of this uid may be able to connect, so every request carries
//! the token from `<name>.token`; the runtime's sandbox keeps other agents
//! from reading it (`LaunchChain::protects_pty_session`).

pub mod holder;
mod screen;

use super::run::TIMEOUT_EXIT;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Longest session name; socket paths have a small OS limit.
const MAX_NAME: usize = 32;
/// Largest request a holder reads.
const MAX_REQUEST_BYTES: u64 = 1024 * 1024;
/// How long either side waits on the socket. Longer than a `stop` takes.
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// How often `wait` looks at the screen.
const WAIT_POLL: Duration = Duration::from_millis(50);
/// What a holder prints on stdout once the session is usable.
const READY: &str = "ready";

#[derive(Debug, Serialize, Deserialize)]
struct Request {
    token: String,
    #[serde(flatten)]
    op: Op,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Op {
    Send { keys: Vec<String>, literal: bool },
    Screen,
    Raw,
    Status,
    Stop,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Reply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// The program's exit code, once it has exited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exited: Option<i32>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    text: String,
    /// Base64, for `raw`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    bytes: String,
    /// `raw` lost its oldest output to the buffer cap.
    #[serde(default)]
    truncated: bool,
}

/// The files of one session.
struct Paths {
    sock: PathBuf,
    token: PathBuf,
    /// Locked by the holder for as long as it lives.
    lock: PathBuf,
}

fn dir() -> PathBuf {
    std::env::temp_dir().join(mur_pty::SESSION_DIR)
}

fn paths(name: &str) -> Result<Paths> {
    ensure!(
        (1..=MAX_NAME).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "session name {name:?}: use 1 to {MAX_NAME} letters, digits, `-` or `_`"
    );
    let file = |ext: &str| dir().join(format!("{name}.{ext}"));
    Ok(Paths {
        sock: file("sock"),
        token: file("token"),
        lock: file("lock"),
    })
}

/// Create the session dir, or check the one there is ours alone. `$TMPDIR`
/// can be the shared `/tmp`, where someone else could have made it first.
fn ensure_dir() -> Result<()> {
    let dir = dir();
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(e).with_context(|| format!("create {}", dir.display()));
        }
        _ => {}
    }
    let meta = std::fs::symlink_metadata(&dir)?;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    ensure!(
        meta.is_dir() && meta.uid() == me && meta.permissions().mode() & 0o077 == 0,
        "{} must be a directory only you can use (mode 0700)",
        dir.display()
    );
    Ok(())
}

pub fn start(name: &str, rows: u16, cols: u16, cmd: &[String]) -> Result<i32> {
    paths(name)?;
    ensure_dir()?;
    let mut holder = Command::new(std::env::current_exe()?)
        .args(["pty", "hold", name])
        .args(["--rows", &rows.to_string(), "--cols", &cols.to_string()])
        .arg("--")
        .args(cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start the session holder")?;
    // The holder closes this pipe as soon as it has said how it went.
    let mut said = String::new();
    if let Some(mut out) = holder.stdout.take() {
        out.read_to_string(&mut said)?;
    }
    match said.trim() {
        READY => {
            println!("started {name}");
            Ok(0)
        }
        "" => bail!("the session holder died before {name} was ready"),
        why => bail!("{why}"),
    }
}

pub fn send(name: &str, keys: Vec<String>, literal: bool) -> Result<i32> {
    ask(name, Op::Send { keys, literal })?;
    Ok(0)
}

pub fn capture(name: &str, raw: bool) -> Result<i32> {
    let reply = ask(name, if raw { Op::Raw } else { Op::Screen })?;
    let mut out = std::io::stdout().lock();
    if raw {
        use base64::Engine;
        out.write_all(&base64::engine::general_purpose::STANDARD.decode(&reply.bytes)?)?;
    } else {
        writeln!(out, "{}", reply.text)?;
    }
    out.flush()?;
    if reply.truncated {
        eprintln!("mur pty: older output was dropped");
    }
    if let Some(code) = reply.exited {
        eprintln!("mur pty: the program has exited with status {code}");
    }
    Ok(0)
}

pub fn wait(name: &str, pattern: &str, timeout: Duration) -> Result<i32> {
    let re = regex::RegexBuilder::new(pattern)
        .multi_line(true)
        .build()
        .context("--for")?;
    let deadline = Instant::now() + timeout;
    loop {
        let reply = ask(name, Op::Screen)?;
        if re.is_match(&reply.text) {
            return Ok(0);
        }
        let (why, code) = if let Some(status) = reply.exited {
            (format!("the program exited with status {status} first"), 1)
        } else if Instant::now() >= deadline {
            (format!("no match after {timeout:?}"), TIMEOUT_EXIT)
        } else {
            std::thread::sleep(WAIT_POLL);
            continue;
        };
        eprintln!("mur pty wait: {why}. The screen shows:\n{}", reply.text);
        return Ok(code);
    }
}

pub fn list() -> Result<i32> {
    let mut names: Vec<String> = match std::fs::read_dir(dir()) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e).with_context(|| format!("read {}", dir().display())),
        Ok(entries) => entries
            .flatten()
            .filter_map(|e| Some(e.file_name().to_str()?.strip_suffix(".sock")?.to_owned()))
            .collect(),
    };
    names.sort();
    for name in names {
        // A holder that was killed leaves its files; `start` replaces them.
        if let Ok(reply) = ask(&name, Op::Status) {
            let state = match reply.exited {
                None => "running".to_owned(),
                Some(code) => format!("exited {code}"),
            };
            println!("{name}\t{state}\t{}", reply.text);
        }
    }
    Ok(0)
}

pub fn stop(name: &str) -> Result<i32> {
    ask(name, Op::Stop)?;
    println!("stopped {name}");
    Ok(0)
}

fn ask(name: &str, op: Op) -> Result<Reply> {
    let paths = paths(name)?;
    let none = || format!("no session named {name} (see `mur pty list`)");
    let token = std::fs::read_to_string(&paths.token).with_context(none)?;
    let mut sock = UnixStream::connect(&paths.sock).with_context(none)?;
    sock.set_read_timeout(Some(IO_TIMEOUT))?;
    sock.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut body = serde_json::to_vec(&Request { token, op })?;
    ensure!(
        body.len() as u64 <= MAX_REQUEST_BYTES,
        "too much to send at once"
    );
    // JSON has no raw newline, so this one ends the request.
    body.push(b'\n');
    sock.write_all(&body)?;
    // Only a holder from before the newline waits for this. A newer one may
    // already have answered and closed, which makes it fail on macOS.
    let _ = sock.shutdown(std::net::Shutdown::Write);
    let mut answer = Vec::new();
    sock.read_to_end(&mut answer)
        .with_context(|| format!("session {name} did not answer"))?;
    let reply: Reply = serde_json::from_slice(&answer)
        .with_context(|| format!("session {name} gave no usable answer"))?;
    match reply.error {
        Some(e) => bail!("{name}: {e}"),
        None => Ok(reply),
    }
}
