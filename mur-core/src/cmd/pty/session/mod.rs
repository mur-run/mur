//! `mur pty start/send/capture/wait/list/stop`: a PTY that stays open between
//! commands.
//!
//! `start` leaves a holder process behind ([`holder`]) that owns the PTY and
//! answers one line of JSON per connection on `$TMPDIR/mur-pty/<name>.sock`.
//! The holder picks the full name ([`mur_common::pty_session::name`]) and
//! changes it when the terminal may have a new user or host, so an approval
//! given for a name never covers more than the person saw.
//!
//! Any process of this uid may be able to connect, so every request carries
//! the token from `<name>.token`; the runtime's sandbox keeps other agents
//! from reading it (`LaunchChain::protects_pty_session`).

mod files;
pub mod holder;
mod program;
mod prompt;
mod screen;

use super::run::TIMEOUT_EXIT;
use anyhow::{Context, Result, bail, ensure};
use files::Paths;
use mur_common::hitl::tool_tier::pty::SEND_SEEN_ENV;
use mur_common::pty_session::name::{MAX_STEM, SessionName, valid_stem};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The smallest terminal. OpenSSH's longest question about a host has to fit
/// in the rows searched for it.
const MIN_COLS: u16 = 40;
const MIN_ROWS: u16 = 5;
/// Largest request a holder reads.
const MAX_REQUEST_BYTES: u64 = 1024 * 1024;
/// How long either side waits on the socket. Longer than a `stop` takes.
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// How often `wait` looks at the screen.
const WAIT_POLL: Duration = Duration::from_millis(50);
/// What a holder prints on stdout, before the full name, once the session is
/// usable.
const READY: &str = "ready ";

#[derive(Debug, Serialize, Deserialize)]
struct Request {
    /// The session meant. A socket and token moved to another session's name
    /// would otherwise take its input.
    name: String,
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
    /// The session's new name, and why it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    renamed: Option<(String, String)>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    text: String,
    /// Base64, for `raw`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    bytes: String,
    /// `raw` lost its oldest output to the buffer cap.
    #[serde(default)]
    truncated: bool,
}

fn check_stem(stem: &str) -> Result<()> {
    ensure!(
        valid_stem(stem),
        "session name {stem:?}: use 1 to {MAX_STEM} letters, digits, `-` or `_`"
    );
    Ok(())
}

pub fn start(name: &str, rows: u16, cols: u16, cmd: &[String]) -> Result<i32> {
    check_stem(name)?;
    ensure!(
        cols >= MIN_COLS && rows >= MIN_ROWS,
        "a terminal needs at least {MIN_COLS} columns and {MIN_ROWS} rows"
    );
    files::ensure_dir()?;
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
    let said = said.trim();
    if let Some(full) = said.strip_prefix(READY) {
        println!("started {full}");
        return Ok(0);
    }
    ensure!(
        !said.is_empty(),
        "the session holder died before {name} was ready"
    );
    bail!("{said}")
}

pub fn send(name: &str, keys: Vec<String>, literal: bool) -> Result<i32> {
    ensure!(
        std::env::var_os(mur_pty::LIFELINE_FD_ENV).is_none()
            || std::env::var_os(SEND_SEEN_ENV).is_some_and(|v| v == "1"),
        "MUR did not recognise this as input to a terminal, so nobody was asked. Nothing was \
         typed. Write it as a plain \"mur pty send <name> …\" command, not in a script or a \
         variable."
    );
    let reply = ask(name, Op::Send { keys, literal })?;
    if let Some((new, why)) = reply.renamed {
        println!("{name} is now {new} ({why})");
    }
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
    for (name, reply) in open_sessions()? {
        let state = match reply.exited {
            None => "running".to_owned(),
            Some(code) => format!("exited {code}"),
        };
        println!("{name}\t{state}\t{}", reply.text);
    }
    Ok(0)
}

/// Every session that answers, with its status, by name. A holder that was
/// killed leaves its files behind; those are skipped. One that is there but
/// gives no answer is named on stderr, so it does not look stopped.
fn open_sessions() -> Result<Vec<(SessionName, Reply)>> {
    let dir = files::dir();
    let mut names: Vec<String> = match std::fs::read_dir(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e).with_context(|| format!("read {}", dir.display())),
        Ok(entries) => entries
            .flatten()
            .filter_map(|e| Some(e.file_name().to_str()?.strip_suffix(".sock")?.to_owned()))
            .collect(),
    };
    names.sort();
    Ok(names
        .iter()
        .filter_map(|n| {
            let name = SessionName::parse(n)?;
            match request(&name, Op::Status) {
                Ok(reply) => Some((name, reply)),
                Err(e) => {
                    if !nobody_there(&e) {
                        eprintln!("mur pty: {name} is not listed: {e:#}");
                    }
                    None
                }
            }
        })
        .collect())
}

/// Did the request fail because no holder has this name any more?
fn nobody_there(e: &anyhow::Error) -> bool {
    use std::io::ErrorKind::{ConnectionRefused, NotFound};
    e.chain()
        .filter_map(|c| c.downcast_ref::<std::io::Error>())
        .any(|io| matches!(io.kind(), ConnectionRefused | NotFound))
}

pub fn stop(name: &str) -> Result<i32> {
    ask(name, Op::Stop)?;
    println!("stopped {name}");
    Ok(0)
}

fn ask(name: &str, op: Op) -> Result<Reply> {
    let known = SessionName::parse(name);
    if let Some(full) = known.as_ref().filter(|n| Paths::of(n).sock.exists()) {
        return request(full, op);
    }
    let why = match &known {
        Some(_) => format!(
            "{name} is not open. It was stopped, its user or host may have changed, or the \
             agent restarted."
        ),
        None => {
            check_stem(name)?;
            format!("{name} is not a full session name.")
        }
    };
    let stem = known.as_ref().map_or(name, SessionName::stem);
    let same_stem: Vec<String> = open_sessions()?
        .into_iter()
        .filter(|(n, _)| n.stem() == stem)
        .map(|(n, _)| n.to_string())
        .collect();
    if same_stem.is_empty() {
        bail!("{why} Start a new one.");
    }
    bail!("{why} Open now: {}", same_stem.join(", "))
}

fn request(name: &SessionName, op: Op) -> Result<Reply> {
    let paths = Paths::of(name);
    let none = || format!("{name} does not answer (see `mur pty list`)");
    let token = std::fs::read_to_string(&paths.token).with_context(none)?;
    let mut sock = UnixStream::connect(&paths.sock).with_context(none)?;
    sock.set_read_timeout(Some(IO_TIMEOUT))?;
    sock.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut body = serde_json::to_vec(&Request {
        name: name.to_string(),
        token,
        op,
    })?;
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
