//! `mur pty` — run programs on a pseudo-terminal from inside an agent
//! (spec 2026-12-06 D7). One surface on both platforms: on macOS the agent
//! may call `openpty()` itself (D2); on Linux it asks the PTY broker its
//! runtime started before the seal (D2L), found through
//! [`mur_pty::BROKER_FD_ENV`].
//!
//! The program always runs as a child of this process, inside whatever
//! sandbox this process is in. Neither this command nor the broker ever
//! runs a program unconfined.

mod keys;
mod run;
mod session;

use anyhow::Result;
use clap::Subcommand;
use std::path::PathBuf;

/// Terminal size when `--rows`/`--cols` are not given.
pub const DEFAULT_ROWS: u16 = 24;
pub const DEFAULT_COLS: u16 = 80;
/// How long `run` lets the program go before killing it.
pub const DEFAULT_RUN_TIMEOUT: &str = "60s";

/// How long `wait` waits for its regex.
pub const DEFAULT_WAIT_TIMEOUT: &str = "30s";

#[derive(Debug, Subcommand)]
pub enum PtyAction {
    /// Run one program on a fresh PTY, feed it input, print the transcript,
    /// and exit with its status. Replaces `script(1)` where an agent cannot
    /// open `/dev/ptmx` itself.
    Run {
        #[arg(long, default_value_t = DEFAULT_ROWS)]
        rows: u16,
        #[arg(long, default_value_t = DEFAULT_COLS)]
        cols: u16,
        /// Bytes to type into the terminal: a file, or `-` for stdin.
        #[arg(long, value_name = "FILE|-")]
        input: Option<PathBuf>,
        /// Kill the program after this long, e.g. `30s`, `5m`.
        #[arg(long, default_value = DEFAULT_RUN_TIMEOUT)]
        timeout: String,
        /// The program and its arguments.
        #[arg(last = true, required = true, num_args = 1..)]
        cmd: Vec<String>,
    },
    /// Start a program on a PTY that stays open between commands. It ends
    /// with `stop`, or when the agent that started it stops. Not available in
    /// release builds yet.
    Start {
        /// Session name: letters, digits, `-` and `_`.
        name: String,
        #[arg(long, default_value_t = DEFAULT_ROWS)]
        rows: u16,
        #[arg(long, default_value_t = DEFAULT_COLS)]
        cols: u16,
        /// The program and its arguments.
        #[arg(last = true, required = true, num_args = 1..)]
        cmd: Vec<String>,
    },
    /// Type into a session. Arguments are tmux-style key names (`Enter`,
    /// `C-c`, `Up`, `Escape`, `M-x`, `F1`); anything else is typed as is.
    Send {
        name: String,
        /// Type every argument as is, even one that names a key.
        #[arg(long)]
        literal: bool,
        #[arg(required = true, num_args = 1.., trailing_var_arg = true, allow_hyphen_values = true)]
        keys: Vec<String>,
    },
    /// Print what the session's screen shows now.
    Capture {
        name: String,
        /// The program's recent output bytes, escape sequences included.
        #[arg(long)]
        raw: bool,
    },
    /// Wait until the screen matches a regex. Exits 124 on timeout, 1 when
    /// the program exits first. Text you typed is on the screen too.
    Wait {
        name: String,
        #[arg(long = "for", value_name = "REGEX")]
        pattern: String,
        #[arg(long, default_value = DEFAULT_WAIT_TIMEOUT)]
        timeout: String,
    },
    /// List open sessions.
    List,
    /// End a session and the program in it.
    Stop { name: String },
    /// The background process behind `start`.
    #[command(hide = true)]
    Hold {
        name: String,
        #[arg(long)]
        rows: u16,
        #[arg(long)]
        cols: u16,
        #[arg(last = true, required = true, num_args = 1..)]
        cmd: Vec<String>,
    },
}

/// Returns the exit code `mur` should exit with.
pub fn run(action: PtyAction) -> Result<i32> {
    match action {
        PtyAction::Run {
            rows,
            cols,
            input,
            timeout,
            cmd,
        } => {
            let timeout = parse_timeout(&timeout)?;
            let input = match input {
                None => Vec::new(),
                Some(p) if p.as_os_str() == "-" => {
                    let mut buf = Vec::new();
                    std::io::Read::read_to_end(&mut std::io::stdin(), &mut buf)?;
                    buf
                }
                Some(p) => std::fs::read(&p)
                    .map_err(|e| anyhow::anyhow!("--input {}: {e}", p.display()))?,
            };
            let pair = open_pair(rows, cols)?;
            run::run(pair, &cmd, &input, timeout, &mut std::io::stdout().lock())
        }
        PtyAction::Start {
            name,
            rows,
            cols,
            cmd,
        } => {
            ensure_sessions_available()?;
            session::start(&name, rows, cols, &cmd)
        }
        PtyAction::Send {
            name,
            literal,
            keys,
        } => session::send(&name, keys, literal),
        PtyAction::Capture { name, raw } => session::capture(&name, raw),
        PtyAction::Wait {
            name,
            pattern,
            timeout,
        } => session::wait(&name, &pattern, parse_timeout(&timeout)?),
        PtyAction::List => session::list(),
        PtyAction::Stop { name } => session::stop(&name),
        PtyAction::Hold {
            name,
            rows,
            cols,
            cmd,
        } => {
            // `hold` opens a session by itself, so `start` alone is no gate.
            ensure_sessions_available()?;
            session::holder::main(&name, rows, cols, &cmd)
        }
    }
}

/// Release builds refuse to open a session until `mur pty send` asks for
/// approval (#3140): the terminal may be logged in to another host, and
/// typing into it runs unasked today. Debug builds keep sessions so their
/// tests still run. No environment variable: an agent could set it.
fn ensure_sessions_available() -> Result<()> {
    anyhow::ensure!(
        cfg!(debug_assertions),
        "terminal sessions are not available in this release yet; use \
         `mur pty run -- <program>` to run one program on a terminal"
    );
    Ok(())
}

fn parse_timeout(s: &str) -> Result<std::time::Duration> {
    mur_common::limits::parse_duration(s)
        .ok_or_else(|| anyhow::anyhow!("--timeout {s:?}: not a duration"))
}

/// A PTY pair from wherever this platform gets one. A broker in the
/// environment wins; otherwise allocate in-process, which works on macOS
/// under D2 and unsandboxed anywhere.
fn open_pair(rows: u16, cols: u16) -> Result<mur_pty::PtyPair> {
    if std::env::var_os(mur_pty::BROKER_FD_ENV).is_some() {
        return Ok(mur_pty::Client::from_env()?.open(rows, cols)?);
    }
    mur_pty::open_local(rows, cols).map_err(|e| {
        anyhow::anyhow!(
            "cannot allocate a PTY: {e}. Inside an agent this needs \
             `mur agent perm allow-pty <agent>` and an agent restart."
        )
    })
}
