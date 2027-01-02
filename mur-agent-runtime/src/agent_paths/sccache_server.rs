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
//! at least every [`KEEP_ALIVE`] until the command ends. One check up front is
//! not enough: a server exits on sccache's idle timeout, and a Rust build can
//! take longer than that to reach its first C compile. A check that fails, the
//! first one included, is tried again while the command runs. After the
//! command the timeout applies again, so no server is kept alive after the
//! agent stops.
//!
//! A server that a compile started during the command is left alone: it may be
//! the kind `make` waits for, and requests would keep it from exiting. See
//! [`SocketState`].

use std::path::Path;
#[cfg(unix)]
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

/// Words that mark a command as one that may compile through sccache.
const BUILD_COMMAND_WORDS: &[&str] = &["cargo", "sccache"];

/// Upper bound on starting a server, and on the whole time a command waits for
/// its first check. The command waits because one that runs before the server
/// is up could start its own from inside `make`.
#[cfg(unix)]
const START_TIMEOUT: Duration = Duration::from_secs(15);

/// Upper bound on a request to a running server. Shorter, because a server
/// that hangs would otherwise only delay the command.
#[cfg(unix)]
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Upper bound on one connect. A connect to a listening socket ends at once;
/// this only makes sure that nothing can hold the command back.
#[cfg(unix)]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// Longest time between two requests to the server. sccache's default idle
/// timeout is 600 s, so a lost request does not end the server.
#[cfg(unix)]
const KEEP_ALIVE: Duration = Duration::from_secs(180);

/// Requests sent within one idle timeout when that is shorter than the default.
#[cfg(unix)]
const REQUESTS_PER_IDLE_TIMEOUT: u32 = 3;

/// Wait before the first retry of a failed check; doubles up to the interval.
#[cfg(unix)]
const FIRST_RETRY: Duration = Duration::from_secs(1);

/// Time between two looks at a server that is not ours. Only a connect, and
/// short, so that ours takes over soon after that server exits.
#[cfg(unix)]
const NOT_OURS_POLL: Duration = Duration::from_secs(1);

const SOCKET_KEY: &str = "SCCACHE_SERVER_UDS";
#[cfg(unix)]
const IDLE_TIMEOUT_KEY: &str = "SCCACHE_IDLE_TIMEOUT";

/// Name of the server's socket in the agent's scratch dir.
pub(crate) const SOCKET_FILE: &str = "sccache.sock";

/// Start of the name a server has until it is moved to the real socket; eight
/// hex digits follow. No longer than [`SOCKET_FILE`], because the length of a
/// socket path is limited.
const NEW_SOCKET_PREFIX: &str = "scc-";

/// sccache 0.23 makes a file with this ending next to a socket.
const LOCK_SUFFIX: &str = ".lock";

/// A name that no other start uses, so that a server left on the name of an
/// interrupted one cannot be in the way.
#[cfg(unix)]
fn new_socket_name() -> String {
    // The last bits of a v7 UUID are random; the first are the time.
    let id = uuid::Uuid::now_v7().as_u128() as u32;
    format!("{NEW_SOCKET_PREFIX}{id:08x}")
}

/// Whether [`new_socket_name`] made `name`, or sccache its lock file.
fn is_new_socket_name(name: &str) -> bool {
    name.strip_suffix(LOCK_SUFFIX)
        .unwrap_or(name)
        .strip_prefix(NEW_SOCKET_PREFIX)
        .is_some_and(|id| id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Whether `command` runs one of [`BUILD_COMMAND_WORDS`] as a program. Quotes
/// also end a word, so that `bash -lc 'cargo build'` counts.
pub fn wants_server(command: &str) -> bool {
    command
        .split(|c: char| {
            c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '\'' | '"' | '`')
        })
        .filter_map(|w| Path::new(w).file_name()?.to_str())
        .any(|w| BUILD_COMMAND_WORDS.contains(&w))
}

/// The value the child will see. Later entries win, as with `Command::envs`.
fn last_value<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

/// The socket the child will use.
pub fn socket_from_env(env: &[(String, String)]) -> Option<&str> {
    last_value(env, SOCKET_KEY)
}

/// Time between two requests: [`KEEP_ALIVE`], or less when the user set a
/// short idle timeout. `0` turns the timeout off in sccache.
#[cfg(unix)]
fn keep_alive_interval(env: &[(String, String)]) -> Duration {
    match last_value(env, IDLE_TIMEOUT_KEY).and_then(|v| v.parse().ok()) {
        None | Some(0) => KEEP_ALIVE,
        Some(secs) => KEEP_ALIVE.min(Duration::from_secs(secs) / REQUESTS_PER_IDLE_TIMEOUT),
    }
}

/// Tells one server on a socket path from the next: each makes its own file.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ServerId {
    inode: u64,
    made_at: std::time::SystemTime,
}

#[cfg(unix)]
impl ServerId {
    fn at(socket: &str) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(socket).ok()?;
        Some(Self {
            inode: meta.ino(),
            made_at: meta.modified().ok()?,
        })
    }
}

/// What the commands that use one socket path know about its server. Shared,
/// because a server that the `make` of one command is waiting for must not be
/// kept up by another one either.
#[cfg(unix)]
#[derive(Default)]
struct SocketState {
    /// Commands that are running now, not those still waiting for a check.
    /// One ends with its shell: a build it leaves behind is not counted.
    running: usize,
    /// The last server we started.
    ours: Option<ServerId>,
    /// The last other server seen, and whether to keep it up.
    other: Option<(ServerId, bool)>,
    /// Held while a server is started, so that commands which begin together
    /// start one and not one each.
    starting: Arc<tokio::sync::Mutex<()>>,
}

#[cfg(unix)]
static SOCKETS: Mutex<Option<HashMap<String, SocketState>>> = Mutex::new(None);

#[cfg(unix)]
fn with_state<T>(socket: &str, f: impl FnOnce(&mut SocketState) -> T) -> T {
    let mut sockets = SOCKETS.lock().unwrap_or_else(|e| e.into_inner());
    let sockets = sockets.get_or_insert_default();
    f(sockets.entry(socket.to_owned()).or_default())
}

/// Whether to keep up the server on `socket`. One that is not ours may have
/// been started by a compile of any running command, so it is kept only when
/// there was none as it was first seen.
#[cfg(unix)]
fn keeps(socket: &str) -> bool {
    let Some(id) = ServerId::at(socket) else {
        return false;
    };
    with_state(socket, |state| {
        if state.ours == Some(id) {
            return true;
        }
        match state.other {
            Some((seen, keep)) if seen == id => keep,
            _ => {
                let keep = state.running == 0;
                state.other = Some((id, keep));
                keep
            }
        }
    })
}

/// Counts a command as running until it is dropped.
#[cfg(unix)]
struct Running(String);

#[cfg(unix)]
impl Running {
    fn new(socket: &str) -> Self {
        with_state(socket, |state| state.running += 1);
        Self(socket.to_owned())
    }
}

#[cfg(unix)]
impl Drop for Running {
    fn drop(&mut self) {
        with_state(&self.0, |state| state.running -= 1);
    }
}

/// Keeps the server up until it is dropped.
pub struct ServerHold {
    checks: tokio::task::JoinHandle<()>,
    #[cfg(unix)]
    _running: Option<Running>,
}

impl Drop for ServerHold {
    fn drop(&mut self) {
        self.checks.abort();
    }
}

#[cfg(all(test, unix))]
impl ServerHold {
    /// A hold without a server that owns `probe` until it is dropped.
    pub(crate) fn for_test(probe: impl Send + 'static) -> Self {
        Self {
            checks: tokio::spawn(async move {
                let _probe = probe;
                std::future::pending::<()>().await
            }),
            _running: None,
        }
    }
}

/// When `command` looks like a build, have the server on the child's socket up
/// before it starts and for as long as the result is held. Best effort: with
/// no sccache on `PATH`, or a server that does not start, the command runs as
/// before.
#[cfg(unix)]
pub async fn hold_for(command: &str, env: &[(String, String)]) -> Option<ServerHold> {
    if !wants_server(command) {
        return None;
    }
    let socket = socket_from_env(env)?.to_owned();
    let (checked, first_check) = tokio::sync::oneshot::channel();
    let mut hold = ServerHold {
        checks: tokio::spawn(keep_up(socket.clone(), env.to_vec(), checked)),
        _running: None,
    };
    // The check goes on in the background when this gives up. An error from
    // the channel means there is no sccache to wait for.
    let _ = tokio::time::timeout(START_TIMEOUT, first_check).await;
    hold._running = Some(Running::new(&socket));
    Some(hold)
}

#[cfg(not(unix))]
pub async fn hold_for(_command: &str, _env: &[(String, String)]) -> Option<ServerHold> {
    None
}

/// Check the server until aborted, and report the end of the first check.
/// Returns only when sccache is not installed.
#[cfg(unix)]
async fn keep_up(
    socket: String,
    env: Vec<(String, String)>,
    checked: tokio::sync::oneshot::Sender<()>,
) {
    let interval = keep_alive_interval(&env);
    let mut checked = Some(checked);
    let mut retry = FIRST_RETRY;
    loop {
        let wait = match start_or_touch(&socket, &env).await {
            Check::Up => {
                retry = FIRST_RETRY;
                interval
            }
            Check::Failed => {
                let wait = retry.min(interval);
                retry = wait * 2;
                wait
            }
            Check::NotOurs => NOT_OURS_POLL,
            Check::NoSccache => return,
        };
        if let Some(tx) = checked.take() {
            let _ = tx.send(());
        }
        tokio::time::sleep(wait).await;
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    /// The server answered, or was started, and is listening.
    Up,
    Failed,
    /// We did not start this server, and a compile may have; see
    /// [`SocketState`].
    NotOurs,
    NoSccache,
}

/// Whether a server listens on `socket`. Never blocks: with a full backlog a
/// blocking connect waits without limit on Linux, a non-blocking one returns
/// `WouldBlock`. There is a server then, only a busy or stuck one.
#[cfg(unix)]
async fn is_listening(socket: &str) -> bool {
    let connect = tokio::net::UnixStream::connect(socket);
    match tokio::time::timeout(CONNECT_TIMEOUT, connect).await {
        Ok(Ok(_)) | Err(_) => true,
        Ok(Err(e)) => e.kind() == std::io::ErrorKind::WouldBlock,
    }
}

/// Send a running server a request, or start one. Only a request restarts the
/// idle timer; a connect does not.
#[cfg(unix)]
async fn start_or_touch(socket: &str, env: &[(String, String)]) -> Check {
    let mut check = Check::Failed;
    if is_listening(socket).await {
        if !keeps(socket) {
            return Check::NotOurs;
        }
        check = call_sccache("--show-stats", REQUEST_TIMEOUT, socket, env).await;
    }
    // Also after the request: a server that exits at that moment is not
    // started again by `--show-stats`, which still exits 0.
    if check != Check::NoSccache && !is_listening(socket).await {
        check = start(socket, env).await;
    }
    if check == Check::Up && !is_listening(socket).await {
        return Check::Failed;
    }
    check
}

/// [`start_and_publish`] in a task of its own. The caller is aborted when its
/// command ends, and a start that is cut short can leave a server running that
/// nothing uses or stops. The task is bounded by the timeouts of its calls.
#[cfg(unix)]
async fn start(socket: &str, env: &[(String, String)]) -> Check {
    let (socket, env) = (socket.to_owned(), env.to_vec());
    tokio::spawn(async move { start_and_publish(&socket, &env).await })
        .await
        .unwrap_or(Check::Failed)
}

/// Start a server and put it on `socket`. It starts on a path that only we use:
/// sccache replaces a socket that is there, so after a start on `socket` itself
/// the server there could be the one of a compile that started at that moment.
#[cfg(unix)]
async fn start_and_publish(socket: &str, env: &[(String, String)]) -> Check {
    let starting = with_state(socket, |state| state.starting.clone());
    let _starting = starting.lock().await;
    if is_listening(socket).await {
        // Another command was first, or a compile. The next check, which is
        // soon, tells which.
        return Check::NotOurs;
    }
    // In the same directory for the rename.
    let own = Path::new(socket).with_file_name(new_socket_name());
    let Some(own) = own.to_str() else {
        return Check::Failed;
    };
    let mut check = call_sccache("--start-server", START_TIMEOUT, own, env).await;
    if check == Check::Up {
        check = publish(own, socket).await;
    }
    if check != Check::Up && is_listening(own).await {
        // Not left to its idle timeout, which the user may have turned off. A
        // server that gets here later exits: nobody waits for its start.
        call_sccache("--stop-server", REQUEST_TIMEOUT, own, env).await;
    }
    // The socket is gone already when it was moved.
    let _ = std::fs::remove_file(own);
    let _ = std::fs::remove_file(format!("{own}{LOCK_SUFFIX}"));
    check
}

/// Move our new server from `own` to `socket`, unless one is there by now.
#[cfg(unix)]
async fn publish(own: &str, socket: &str) -> Check {
    let Some(id) = ServerId::at(own) else {
        return Check::Failed;
    };
    if is_listening(socket).await {
        return Check::NotOurs;
    }
    // Before the rename, so that no other command takes it for a foreign one.
    with_state(socket, |state| state.ours = Some(id));
    if let Err(e) = std::fs::rename(own, socket) {
        tracing::warn!(socket, error = %e, "sccache socket not moved into place");
        return Check::Failed;
    }
    Check::Up
}

/// One `sccache` call; [`Check::Up`] when it succeeded.
#[cfg(unix)]
async fn call_sccache(arg: &str, limit: Duration, socket: &str, env: &[(String, String)]) -> Check {
    let call = tokio::process::Command::new("sccache")
        .arg(arg)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .env(SOCKET_KEY, socket)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(limit, call).await {
        Ok(Ok(out)) if out.status.success() => return Check::Up,
        Ok(Ok(out)) => tracing::warn!(
            socket,
            arg,
            stderr = %String::from_utf8_lossy(&out.stderr).trim(),
            "sccache call failed"
        ),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => return Check::NoSccache,
        Ok(Err(e)) => tracing::warn!(socket, arg, error = %e, "could not run sccache"),
        Err(_) => tracing::warn!(socket, arg, "sccache call timed out"),
    }
    Check::Failed
}

/// Cut off a server that an earlier run of the agent left in `scratch`. The
/// server runs the compilers itself, in the sandbox of the run that started
/// it, so grants that changed since then would not apply to a build. Without
/// its socket nothing can reach it: the next build starts a new server and the
/// old one exits on its idle timeout, if the user did not turn that off. The
/// same for a server whose start the end of that run interrupted.
pub fn cut_off_previous(scratch: &Path) {
    let interrupted = std::fs::read_dir(scratch)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(is_new_socket_name))
        .map(|e| e.path());
    for path in interrupted.chain([scratch.join(SOCKET_FILE)]) {
        if let Err(e) = std::fs::remove_file(&path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(socket = %path.display(), error = %e, "old sccache socket not removed");
        }
    }
}

#[cfg(all(test, unix))]
#[path = "sccache_server_tests.rs"]
mod tests;
