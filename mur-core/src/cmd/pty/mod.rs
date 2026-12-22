//! `mur pty` — run programs on a pseudo-terminal from inside an agent
//! (spec 2026-12-06 D7). One surface on both platforms: on macOS the agent
//! may call `openpty()` itself (D2); on Linux it asks the PTY broker its
//! runtime started before the seal (D2L), found through
//! [`mur_pty::BROKER_FD_ENV`].
//!
//! The program always runs as a child of this process, inside whatever
//! sandbox this process is in. Neither this command nor the broker ever
//! runs a program unconfined.

mod run;

use anyhow::Result;
use clap::Subcommand;
use std::path::PathBuf;

/// Terminal size when `--rows`/`--cols` are not given.
pub const DEFAULT_ROWS: u16 = 24;
pub const DEFAULT_COLS: u16 = 80;
/// How long `run` lets the program go before killing it.
pub const DEFAULT_RUN_TIMEOUT: &str = "60s";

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
            let timeout = mur_common::limits::parse_duration(&timeout)
                .ok_or_else(|| anyhow::anyhow!("--timeout {timeout:?}: not a duration"))?;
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
    }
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
