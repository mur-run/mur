//! Keep the agent's own sccache server up while a build runs.
//!
//! [`super::cache_env`] gives every agent its own `SCCACHE_SERVER_UDS`, so no
//! server is listening there until something starts one. That must not be left
//! to the compiles of a build:
//!
//! - Parallel C compiles (CMake for `whisper-rs-sys`'s ggml) each try to start
//!   the server at once and the loser fails with
//!   `Server startup failed: File exists (os error 17)`.
//! - A server started from inside `make` keeps the pipe of make's jobserver
//!   open (sccache before 0.18), and `make` waits until that server exits
//!   (#3353).
//!
//! So [`hold_for`] starts the server before the command and sends it a request
//! every [`KEEP_ALIVE`] until the command ends. One check up front is not
//! enough: a server exits on sccache's idle timeout, and a Rust build can take
//! longer than that to reach its first C compile. After the command the
//! timeout applies again, so no server is kept alive after the agent stops.

use std::path::Path;
use std::time::Duration;

/// Words that mark a command as one that may compile through sccache.
const BUILD_COMMAND_WORDS: &[&str] = &["cargo", "sccache"];

/// Upper bound on one `sccache` call; a hung one must not hold the user's
/// command forever.
const CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// Time between two requests to the server. sccache's default idle timeout is
/// 600 s, so a lost request does not end the server.
const KEEP_ALIVE: Duration = Duration::from_secs(180);

const SOCKET_KEY: &str = "SCCACHE_SERVER_UDS";

/// Name of the server's socket in the agent's scratch dir.
pub(crate) const SOCKET_FILE: &str = "sccache.sock";

/// Whether `command` runs one of [`BUILD_COMMAND_WORDS`] as a program.
pub fn wants_server(command: &str) -> bool {
    command
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')'))
        .filter_map(|w| Path::new(w).file_name()?.to_str())
        .any(|w| BUILD_COMMAND_WORDS.contains(&w))
}

/// The socket the child will use. Later entries win, as with `Command::envs`.
pub fn socket_from_env(env: &[(String, String)]) -> Option<&str> {
    env.iter()
        .rev()
        .find(|(k, _)| k == SOCKET_KEY)
        .map(|(_, v)| v.as_str())
}

/// Keeps the server up until it is dropped.
pub struct ServerHold(tokio::task::JoinHandle<()>);

impl Drop for ServerHold {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(all(test, unix))]
impl ServerHold {
    /// A hold without a server that owns `probe` until it is dropped.
    pub(crate) fn for_test(probe: impl Send + 'static) -> Self {
        Self(tokio::spawn(async move {
            let _probe = probe;
            std::future::pending::<()>().await
        }))
    }
}

/// When `command` looks like a build, have the server on the child's socket up
/// before it starts and for as long as the result is held. Best effort: with
/// no sccache on `PATH`, or a server that does not start, the command runs as
/// before.
#[cfg(unix)]
pub async fn hold_for(command: &str, env: &[(String, String)]) -> Option<ServerHold> {
    hold_every(KEEP_ALIVE, command, env).await
}

#[cfg(not(unix))]
pub async fn hold_for(_command: &str, _env: &[(String, String)]) -> Option<ServerHold> {
    None
}

#[cfg(unix)]
async fn hold_every(
    interval: Duration,
    command: &str,
    env: &[(String, String)],
) -> Option<ServerHold> {
    if !wants_server(command) {
        return None;
    }
    let socket = socket_from_env(env)?.to_owned();
    if !start_or_touch(&socket, env).await {
        return None;
    }
    let env = env.to_vec();
    Some(ServerHold(tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            start_or_touch(&socket, &env).await;
        }
    })))
}

/// Start the server, or send a running one a request. Only a request restarts
/// its idle timer; a connect does not. Returns whether a server is listening
/// afterwards.
#[cfg(unix)]
async fn start_or_touch(socket: &str, env: &[(String, String)]) -> bool {
    let is_up = || std::os::unix::net::UnixStream::connect(socket).is_ok();
    let arg = if is_up() {
        "--show-stats"
    } else {
        "--start-server"
    };
    let call = tokio::process::Command::new("sccache")
        .arg(arg)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(CALL_TIMEOUT, call).await {
        Ok(Ok(out)) if out.status.success() => {}
        Ok(Ok(out)) => tracing::warn!(
            socket,
            arg,
            stderr = %String::from_utf8_lossy(&out.stderr).trim(),
            "sccache call failed"
        ),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(Err(e)) => tracing::warn!(socket, arg, error = %e, "could not run sccache"),
        Err(_) => tracing::warn!(socket, arg, "sccache call timed out"),
    }
    is_up()
}

/// Cut off a server that an earlier run of the agent left in `scratch`. The
/// server runs the compilers itself, in the sandbox of the run that started
/// it, so grants that changed since then would not apply to a build. Without
/// its socket nothing can reach it: the next build starts a new server and the
/// old one exits on its idle timeout.
pub fn cut_off_previous(scratch: &Path) {
    let socket = scratch.join(SOCKET_FILE);
    if let Err(e) = std::fs::remove_file(&socket)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(socket = %socket.display(), error = %e, "old sccache socket not removed");
    }
}

#[cfg(all(test, unix))]
#[path = "sccache_server_tests.rs"]
mod tests;
