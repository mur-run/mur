use super::*;

fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn build_commands_want_the_server() {
    for c in [
        "cargo build",
        "cd x && cargo nextest run --workspace",
        "RUSTC_WRAPPER= /usr/local/bin/cargo test",
        "(cargo clippy)|tail -2",
        "sccache --show-stats",
        "bash -lc 'cargo build'",
        "sh -c \"cargo test\"",
        "v=`cargo --version`",
        "\"$HOME/.cargo/bin/cargo\" build",
    ] {
        assert!(wants_server(c), "{c}");
    }
}

#[test]
fn other_commands_do_not() {
    for c in [
        "ls -la",
        "git log -1",
        "echo cargo-ish",
        "cat Cargo.toml",
        "echo 'cargo-ish'",
        "cat \"Cargo.toml\"",
    ] {
        assert!(!wants_server(c), "{c}");
    }
}

/// A word match, not a parse: `cargo` as an argument also counts. The cost
/// is one short `sccache` call (and at most one idle server), which is why a
/// looser match is preferred over missing a real build.
#[test]
fn cargo_as_an_argument_also_counts() {
    assert!(wants_server("grep -rn cargo docs"));
}

#[test]
fn the_last_socket_entry_wins() {
    let e = env(&[
        ("SCCACHE_SERVER_UDS", "/a"),
        ("X", "1"),
        ("SCCACHE_SERVER_UDS", "/b"),
    ]);
    assert_eq!(socket_from_env(&e), Some("/b"));
    assert_eq!(socket_from_env(&env(&[("X", "1")])), None);
}

/// Room for a slow machine in the tests of an upper bound. Less than
/// [`REQUEST_TIMEOUT`], so that one more call does not fit in.
const SLACK: Duration = Duration::from_secs(3);

/// Set to `1` where sccache must be there, as in CI. A skipped test passes, so
/// without this nobody would notice that these tests stopped running.
const REQUIRE_SCCACHE_ENV: &str = "MUR_TEST_REQUIRE_SCCACHE";

/// The real sccache on a socket of its own. Stopped on drop, so a failed
/// assertion does not leave a server behind.
struct RealSccache {
    dir: tempfile::TempDir,
    env: Vec<(String, String)>,
}

impl RealSccache {
    /// `None` where sccache is not installed; the test is then skipped, or
    /// fails with [`REQUIRE_SCCACHE_ENV`].
    fn new(extra: &[(&str, &str)]) -> Option<Self> {
        // A PATH that cannot be read has no sccache on it. Not an early
        // return, which would skip the check below.
        let path = std::env::var("PATH").unwrap_or_default();
        if !std::env::split_paths(&path).any(|d| d.join("sccache").is_file()) {
            if std::env::var(REQUIRE_SCCACHE_ENV).as_deref() == Ok("1") {
                panic!("{REQUIRE_SCCACHE_ENV}=1 but sccache is not on PATH");
            }
            eprintln!("sccache not on PATH; skipping");
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        let mut e = env(&[
            ("PATH", &path),
            ("SCCACHE_SERVER_UDS", &at(SOCKET_FILE)),
            ("SCCACHE_DIR", &at("c")),
        ]);
        e.extend(env(extra));
        Some(Self { dir, env: e })
    }

    fn socket(&self) -> std::path::PathBuf {
        self.dir.path().join(SOCKET_FILE)
    }

    fn is_up(&self) -> bool {
        std::os::unix::net::UnixStream::connect(self.socket()).is_ok()
    }

    /// Changes when another server takes over: each one makes its own socket.
    /// Not the inode, which Linux can use again.
    fn socket_made_at(&self) -> std::time::SystemTime {
        std::fs::metadata(self.socket())
            .unwrap()
            .modified()
            .unwrap()
    }
}

/// A stand-in `sccache` in a directory of its own. Next to the test binary: an
/// agent's sandbox may refuse to run a script from the temp dir.
fn script_bin(body: &str) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let exe = std::env::current_exe().unwrap();
    let bin = tempfile::tempdir_in(exe.parent().unwrap()).unwrap();
    let script = bin.path().join("sccache");
    std::fs::write(&script, format!("#!/usr/bin/env bash\n{body}\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

impl RealSccache {
    /// Run `prelude` before each call of the real sccache, which it can use
    /// as `$real`. Ends when the result is dropped.
    fn wrap(&mut self, prelude: &str) -> tempfile::TempDir {
        let path = last_value(&self.env, "PATH").unwrap().to_owned();
        let real = std::env::split_paths(&path)
            .map(|d| d.join("sccache"))
            .find(|p| p.is_file())
            .unwrap();
        let bin = script_bin(&format!(
            "real='{}'\n{prelude}\nexec \"$real\" \"$@\"",
            real.display()
        ));
        let path = format!("{}:{path}", bin.path().display());
        self.env.push(("PATH".to_string(), path));
        bin
    }

    /// Start a server the way something other than `hold_for` would.
    fn start_on(&self, socket: &std::path::Path) {
        let out = std::process::Command::new("sccache")
            .arg("--start-server")
            .env_clear()
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .env(SOCKET_KEY, socket)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    /// Held past its idle timeout, the server is still the same one.
    async fn assert_held(&self, command_time: Duration) {
        let first = self.socket_made_at();
        tokio::time::sleep(command_time).await;
        assert!(self.is_up(), "the server exited during the build");
        assert_eq!(self.socket_made_at(), first, "the server was replaced");
    }
}

/// Whether a server listens on `socket` within `limit`.
async fn comes_up(socket: &std::path::Path, limit: Duration) -> bool {
    let up = || std::os::unix::net::UnixStream::connect(socket).is_ok();
    let t0 = std::time::Instant::now();
    while !up() && t0.elapsed() < limit {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    up()
}

impl Drop for RealSccache {
    fn drop(&mut self) {
        let _ = std::process::Command::new("sccache")
            .arg("--stop-server")
            .env("SCCACHE_SERVER_UDS", self.socket())
            .output();
    }
}

/// #1860 follow-up, end to end with the real sccache: after `hold_for` a server is
/// listening on the child's socket, so parallel compiles find it instead of
/// racing to start one.
#[tokio::test]
async fn hold_for_leaves_a_server_listening_on_the_socket() {
    let Some(s) = RealSccache::new(&[]) else {
        return;
    };
    assert!(!s.is_up());
    let _hold = hold_for("cargo build", &s.env).await;
    assert!(s.is_up(), "no server on {}", s.socket().display());
}

/// A server that was already idle must not exit early in the next build.
#[tokio::test]
async fn a_build_restarts_the_idle_timer_of_a_running_server() {
    let Some(s) = RealSccache::new(&[("SCCACHE_IDLE_TIMEOUT", "8")]) else {
        return;
    };
    let most_of_the_timeout = Duration::from_secs(5);
    drop(hold_for("cargo build", &s.env).await);
    let first = s.socket_made_at();
    tokio::time::sleep(most_of_the_timeout).await;
    drop(hold_for("cargo build", &s.env).await);
    tokio::time::sleep(most_of_the_timeout).await;
    assert!(s.is_up(), "the server exited on the timer of its start");
    assert_eq!(s.socket_made_at(), first, "the server was replaced");
}

/// The first compile can come later than the idle timeout (#3353).
#[tokio::test]
async fn a_held_server_outlives_its_idle_timeout() {
    let Some(s) = RealSccache::new(&[("SCCACHE_IDLE_TIMEOUT", "4")]) else {
        return;
    };
    let hold = hold_for("cargo build", &s.env).await;
    s.assert_held(Duration::from_secs(8)).await;
    drop(hold);
    let dropped = std::time::Instant::now();
    while s.is_up() && dropped.elapsed() < Duration::from_secs(30) {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(!s.is_up(), "the server was kept up after the build");
    // What it left on the socket is not in the way of the next one.
    let _next = hold_for("cargo build", &s.env).await;
    assert!(s.is_up(), "no server after the idle exit");
}

/// A server that was there before the command is held too, whoever started it.
#[tokio::test]
async fn a_server_from_before_the_command_is_held() {
    let Some(s) = RealSccache::new(&[("SCCACHE_IDLE_TIMEOUT", "4")]) else {
        return;
    };
    s.start_on(&s.socket());
    let _hold = hold_for("cargo build", &s.env).await;
    s.assert_held(Duration::from_secs(8)).await;
}

/// Commands that begin together use one server, and all of them hold it.
#[tokio::test]
async fn commands_that_begin_together_share_one_server() {
    let Some(mut s) = RealSccache::new(&[("SCCACHE_IDLE_TIMEOUT", "4")]) else {
        return;
    };
    let log = s.dir.path().join("log");
    let _bin = s.wrap(&format!("echo \"$1\" >> '{}'", log.display()));
    let (a, b) = tokio::join!(
        hold_for("cargo build", &s.env),
        hold_for("cargo test", &s.env)
    );
    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(calls.matches("--start-server").count(), 1, "{calls}");
    // The one that did not start the server must hold it on its own.
    drop(a);
    s.assert_held(Duration::from_secs(8)).await;
    drop(b);
}

/// `make` may be waiting for a server that one of its compiles started (#3353).
/// Requests would keep that server, and so the build, from ever ending.
#[tokio::test]
async fn a_server_started_during_the_command_is_left_to_exit() {
    let Some(mut s) = RealSccache::new(&[("SCCACHE_IDLE_TIMEOUT", "6")]) else {
        return;
    };
    // No server can start on the socket while a file is in the place of its
    // directory, so the command begins without one.
    let (late, ready) = (s.dir.path().join("late"), s.dir.path().join("ready"));
    std::fs::write(&late, "").unwrap();
    std::fs::create_dir(&ready).unwrap();
    let socket = late.join(SOCKET_FILE);
    s.env.push((
        SOCKET_KEY.to_string(),
        socket.to_string_lossy().into_owned(),
    ));
    let hold = hold_for("cargo build", &s.env).await;
    let started = std::time::Instant::now();
    // The rename makes a server that already listens appear on the socket.
    s.start_on(&ready.join(SOCKET_FILE));
    std::fs::remove_file(&late).unwrap();
    std::fs::rename(&ready, &late).unwrap();
    let id = || ServerId::at(&socket.to_string_lossy());
    let theirs = id();
    assert!(theirs.is_some());
    // Time for the first command to see it. A second one must not keep it up
    // either, although it was there before that one: a single request now
    // would let it live for 10 seconds instead of 6.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let second = hold_for("cargo test", &s.env).await;
    while id() == theirs && started.elapsed() < Duration::from_secs(9) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (ours, up) = (id(), comes_up(&socket, Duration::from_secs(5)).await);
    drop((hold, second));
    let _ = std::process::Command::new("sccache")
        .arg("--stop-server")
        .env(SOCKET_KEY, &socket)
        .output();
    assert_ne!(ours, theirs, "the server of the compile was kept up");
    assert!(up, "ours did not take over");
}

/// The same when another command is the first to see that server: it was there
/// before that command, but not before the one whose `make` may wait for it.
/// Needs no sccache.
#[tokio::test]
async fn a_second_command_does_not_keep_up_the_server_of_the_first() {
    let d = tempfile::tempdir().unwrap();
    let (socket, log) = (d.path().join(SOCKET_FILE), d.path().join("log"));
    // Records its calls and starts nothing.
    let bin = script_bin(&format!(
        "echo \"$1\" >> '{}'\n[ \"$1\" != --start-server ]",
        log.display()
    ));
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap()
    );
    let e = env(&[("PATH", &path), (SOCKET_KEY, &socket.to_string_lossy())]);
    let calls = || std::fs::read_to_string(&log).unwrap_or_default();
    let requests = || calls().matches("--show-stats").count();

    let first = hold_for("cargo build", &e).await;
    assert!(
        calls().contains("--start-server"),
        "the stand-in was not run"
    );
    let _theirs = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    drop(hold_for("grep cargo x", &e).await);
    // More than the wait of the first command before it looks again.
    tokio::time::sleep(FIRST_RETRY * 4).await;
    assert_eq!(requests(), 0, "the server of the first command was kept up");

    // A build that the first command left behind may still wait for it.
    drop(first);
    let _third = hold_for("cargo build", &e).await;
    assert_eq!(requests(), 0, "it was kept up after the first command");
}

/// A stand-in whose `--start-server` reports the socket it was given and waits
/// until the test has made a server there. Needs no sccache.
struct SlowStart {
    dir: tempfile::TempDir,
    _bin: tempfile::TempDir,
    env: Vec<(String, String)>,
}

impl SlowStart {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        let bin = script_bin(&format!(
            "if [ \"$1\" = --start-server ]; then\n\
             [ -e '{refuse}' ] && exit 2\n\
             printf %s \"$SCCACHE_SERVER_UDS\" > '{asked}.tmp'; mv '{asked}.tmp' '{asked}'\n\
             while [ ! -e '{go}' ]; do sleep 0.05; done\n\
             [ ! -e '{fail}' ]\n\
             else echo \"$1 $SCCACHE_SERVER_UDS\" >> '{log}'; fi",
            refuse = at("refuse"),
            asked = at("asked"),
            go = at("go"),
            fail = at("fail"),
            log = at("log"),
        ));
        let path = format!(
            "{}:{}",
            bin.path().display(),
            std::env::var("PATH").unwrap()
        );
        let env = env(&[
            ("PATH", &path),
            (SOCKET_KEY, &at(SOCKET_FILE)),
            // One check a second.
            (IDLE_TIMEOUT_KEY, "3"),
        ]);
        // The command begins without a server.
        std::fs::write(at("refuse"), "").unwrap();
        Self {
            dir,
            _bin: bin,
            env,
        }
    }

    fn at(&self, name: &str) -> std::path::PathBuf {
        self.dir.path().join(name)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.at("log")).unwrap_or_default()
    }

    fn requests(&self) -> usize {
        self.log().matches("--show-stats").count()
    }

    /// The path the last start was given.
    fn asked(&self) -> std::path::PathBuf {
        std::fs::read_to_string(self.at("asked")).unwrap().into()
    }

    /// Let the next start begin, and make the server it asks for.
    async fn serve_start(&self) -> std::os::unix::net::UnixListener {
        let _ = std::fs::remove_file(self.at("refuse"));
        let t0 = std::time::Instant::now();
        while !self.at("asked").exists() {
            assert!(t0.elapsed() < START_TIMEOUT, "no start");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Fails when something is there: every start has a path of its own.
        std::os::unix::net::UnixListener::bind(self.asked()).unwrap()
    }

    /// Replace what is on the command's socket, as a compile's start would.
    fn compile_starts_a_server(&self) -> std::os::unix::net::UnixListener {
        let _ = std::fs::remove_file(self.at(SOCKET_FILE));
        std::os::unix::net::UnixListener::bind(self.at(SOCKET_FILE)).unwrap()
    }
}

/// Wait until nothing is at `path`.
async fn gone(path: &std::path::Path) {
    let t0 = std::time::Instant::now();
    while path.exists() {
        assert!(t0.elapsed() < START_TIMEOUT, "{} is left", path.display());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A command that ends during the start must not leave a server on a path that
/// nothing uses or cleans up.
#[tokio::test]
async fn a_start_goes_on_when_its_command_ends() {
    let s = SlowStart::new();
    let hold = hold_for("cargo build", &s.env).await;
    let _ours = s.serve_start().await;
    drop(hold);
    // Time for the abort to take effect.
    tokio::time::sleep(Duration::from_millis(200)).await;
    std::fs::write(s.at("go"), "").unwrap();
    gone(&s.asked()).await;
    assert!(comes_up(&s.at(SOCKET_FILE), Duration::ZERO).await);
}

/// A start that fails with its server up, as on a timeout: the server is
/// stopped, and is not in the way of the next start even if it stays.
#[tokio::test]
async fn a_failed_start_does_not_block_the_next_one() {
    let s = SlowStart::new();
    let _hold = hold_for("cargo build", &s.env).await;
    std::fs::write(s.at("fail"), "").unwrap();
    let _stays = s.serve_start().await;
    let first = s.asked();
    std::fs::write(s.at("refuse"), "").unwrap();
    std::fs::write(s.at("go"), "").unwrap();
    gone(&first).await;
    let stop = format!("--stop-server {}", first.display());
    assert!(s.log().contains(&stop), "not stopped: {}", s.log());

    // `go` too: the next start must wait until its server is there.
    for name in ["asked", "fail", "go"] {
        std::fs::remove_file(s.at(name)).unwrap();
    }
    let _ours = s.serve_start().await;
    assert_ne!(s.asked(), first, "the path was used again");
    std::fs::write(s.at("go"), "").unwrap();
    assert!(comes_up(&s.at(SOCKET_FILE), START_TIMEOUT).await);
}

/// Our server is stopped when one of a compile was first. Without an idle
/// timeout it would run forever.
#[tokio::test]
async fn a_server_that_lost_the_race_is_stopped() {
    let Some(mut s) = RealSccache::new(&[("SCCACHE_IDLE_TIMEOUT", "0")]) else {
        return;
    };
    let at = |name: &str| s.dir.path().join(name);
    let (theirs, kept, ready) = (at(SOCKET_FILE), at("kept"), at("ready"));
    // The compile's server appears while ours starts. The second name of our
    // socket shows whether ours still runs after the first one is removed.
    let _theirs = std::os::unix::net::UnixListener::bind(&ready).unwrap();
    let _bin = s.wrap(&format!(
        "if [ \"$1\" = --start-server ]; then\n\
         \"$real\" \"$@\" || exit\n\
         ln \"$SCCACHE_SERVER_UDS\" '{}' && mv '{}' '{}'\n\
         exit\n\
         fi",
        kept.display(),
        ready.display(),
        theirs.display()
    ));
    let _hold = hold_for("cargo build", &s.env).await;
    assert!(kept.exists(), "ours was not started");
    let t0 = std::time::Instant::now();
    let runs = || std::os::unix::net::UnixStream::connect(&kept).is_ok();
    while runs() && t0.elapsed() < START_TIMEOUT {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let left = runs();
    let _ = std::process::Command::new("sccache")
        .arg("--stop-server")
        .env(SOCKET_KEY, &kept)
        .output();
    assert!(!left, "ours still runs");
}

/// A run that ended during a start leaves a server on the path of that start.
#[test]
fn a_boot_cuts_off_an_interrupted_start() {
    let d = tempfile::tempdir().unwrap();
    let name = new_socket_name();
    assert!(name.len() <= SOCKET_FILE.len(), "{name}");
    let socket = d.path().join(&name);
    let lock = d.path().join(format!("{name}{LOCK_SUFFIX}"));
    let _old = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let others = ["scc-notes", "scc-1234567", "scc-123456789", "x.lock"].map(|n| d.path().join(n));
    for f in others.iter().chain([&lock]) {
        std::fs::write(f, "").unwrap();
    }
    cut_off_previous(d.path());
    assert!(std::os::unix::net::UnixStream::connect(&socket).is_err());
    assert!(!lock.exists());
    for f in &others {
        assert!(f.exists(), "{} was removed", f.display());
    }
}

/// A compile starts a server while ours is starting. Ours succeeds too, which
/// must not make the other one look like ours.
#[tokio::test]
async fn a_start_that_succeeds_does_not_claim_the_server_of_a_compile() {
    let s = SlowStart::new();
    let _hold = hold_for("cargo build", &s.env).await;
    let _ours = s.serve_start().await;
    let _theirs = s.compile_starts_a_server();
    std::fs::write(s.at("go"), "").unwrap();
    gone(&s.asked()).await;
    tokio::time::sleep(FIRST_RETRY * 4).await;
    assert_eq!(s.requests(), 0, "the server of the compile was kept up");
}

/// The same when the server of the compile takes the place of ours later.
#[tokio::test]
async fn a_server_that_replaces_ours_is_not_kept_up() {
    let s = SlowStart::new();
    let _hold = hold_for("cargo build", &s.env).await;
    let _ours = s.serve_start().await;
    std::fs::write(s.at("go"), "").unwrap();
    let t0 = std::time::Instant::now();
    while s.requests() == 0 {
        assert!(t0.elapsed() < START_TIMEOUT, "ours was not kept up");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _theirs = s.compile_starts_a_server();
    // A check that had already begun may still send its request.
    tokio::time::sleep(FIRST_RETRY).await;
    let before = s.requests();
    tokio::time::sleep(FIRST_RETRY * 4).await;
    assert_eq!(
        s.requests(),
        before,
        "the server of the compile was kept up"
    );
}

/// A stuck server with a full backlog: a blocking connect would wait for it
/// without limit on Linux. Needs no sccache, so it also runs in CI.
#[tokio::test]
async fn a_full_backlog_does_not_block_the_command() {
    let d = tempfile::tempdir().unwrap();
    let socket = d.path().join(SOCKET_FILE);
    let server = tokio::net::UnixSocket::new_stream().unwrap();
    server.bind(&socket).unwrap();
    let _stuck = server.listen(1).unwrap();
    let mut waiting = Vec::new();
    let full = loop {
        let connect = tokio::net::UnixStream::connect(&socket);
        match tokio::time::timeout(REQUEST_TIMEOUT, connect).await {
            Ok(Ok(c)) => waiting.push(c),
            Ok(Err(e)) => break e,
            Err(_) => panic!("a connect blocked"),
        }
        assert!(waiting.len() < 1000, "the backlog never filled up");
    };
    let path = socket.to_string_lossy().into_owned();
    if cfg!(target_os = "linux") {
        assert_eq!(full.kind(), std::io::ErrorKind::WouldBlock);
        assert!(is_listening(&path).await, "a stuck server is still there");
    }
    let no_sccache = d.path().to_string_lossy().into_owned();
    let e = env(&[("PATH", &no_sccache), (SOCKET_KEY, &path)]);
    let t0 = std::time::Instant::now();
    let _hold = hold_for("cargo build", &e).await;
    assert!(t0.elapsed() < REQUEST_TIMEOUT, "waited {:?}", t0.elapsed());
}

/// The timeouts of the calls do not add up. Needs no sccache.
#[tokio::test]
async fn the_wait_for_the_first_check_is_bounded() {
    let d = tempfile::tempdir().unwrap();
    let socket = d.path().join(SOCKET_FILE);
    let _hung = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    // The request hangs and the server goes away, then the start hangs too.
    let bin = script_bin("[ \"$1\" = --show-stats ] && rm \"$SCCACHE_SERVER_UDS\"\nexec sleep 60");
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap()
    );
    let e = env(&[("PATH", &path), (SOCKET_KEY, &socket.to_string_lossy())]);
    let t0 = std::time::Instant::now();
    let _hold = hold_for("cargo build", &e).await;
    let waited = t0.elapsed();
    assert!(!socket.exists(), "the request was not sent");
    assert!(waited < START_TIMEOUT + SLACK, "waited {waited:?}");
}

/// A first check that fails must not leave the whole build without a server.
#[tokio::test]
async fn a_failed_first_check_is_tried_again() {
    let Some(mut s) = RealSccache::new(&[]) else {
        return;
    };
    // The socket cannot be made while a file is in the place of its directory.
    let late = s.dir.path().join("late");
    std::fs::write(&late, "").unwrap();
    let socket = late.join(SOCKET_FILE);
    s.env.push((
        SOCKET_KEY.to_string(),
        socket.to_string_lossy().into_owned(),
    ));
    let hold = hold_for("cargo build", &s.env).await;
    assert!(hold.is_some());
    assert!(!comes_up(&socket, Duration::ZERO).await);
    std::fs::remove_file(&late).unwrap();
    std::fs::create_dir(&late).unwrap();
    let recovered = comes_up(&socket, Duration::from_secs(20)).await;
    drop(hold);
    let _ = std::process::Command::new("sccache")
        .arg("--stop-server")
        .env(SOCKET_KEY, &socket)
        .output();
    assert!(recovered, "no server after the first check failed");
}

/// `--show-stats` exits 0 when the server goes away under it, and starts none.
#[tokio::test]
async fn a_server_that_exits_during_the_check_is_replaced() {
    let Some(s) = RealSccache::new(&[]) else {
        return;
    };
    let old = std::os::unix::net::UnixListener::bind(s.socket()).unwrap();
    // Takes the connect that finds it, then exits.
    let exits = std::thread::spawn(move || drop(old.accept()));
    let _hold = hold_for("cargo build", &s.env).await;
    // At once: a later retry would be too late for the command.
    assert!(s.is_up(), "no server after the old one exited");
    exits.join().unwrap();
}

/// The command must not run before a server that starts slowly is up, or its
/// compiles could start one from inside `make`.
#[tokio::test]
async fn the_command_waits_for_a_slow_start() {
    let Some(mut s) = RealSccache::new(&[]) else {
        return;
    };
    let delay = (REQUEST_TIMEOUT + Duration::from_secs(1)).as_secs();
    let _bin = s.wrap(&format!("[ \"$1\" = --start-server ] && sleep {delay}"));
    let t0 = std::time::Instant::now();
    let _hold = hold_for("cargo build", &s.env).await;
    assert!(s.is_up(), "the command ran before the server was up");
    assert!(
        t0.elapsed() >= REQUEST_TIMEOUT,
        "the slow start was not used"
    );
}

/// A server that accepts but never answers must not hold the command back for
/// the whole call timeout.
#[tokio::test]
async fn a_hung_server_delays_the_command_only_briefly() {
    let Some(s) = RealSccache::new(&[]) else {
        return;
    };
    let _hung = std::os::unix::net::UnixListener::bind(s.socket()).unwrap();
    let t0 = std::time::Instant::now();
    let hold = hold_for("grep -rn cargo docs", &s.env).await;
    assert!(hold.is_some());
    let waited = t0.elapsed();
    assert!(waited < REQUEST_TIMEOUT + SLACK, "waited {waited:?}");
}

#[test]
fn a_short_idle_timeout_shortens_the_interval() {
    let at = |v: &str| keep_alive_interval(&env(&[(IDLE_TIMEOUT_KEY, v)]));
    assert_eq!(keep_alive_interval(&[]), KEEP_ALIVE);
    assert_eq!(at("60"), Duration::from_secs(20));
    assert_eq!(at("7200"), KEEP_ALIVE);
    assert_eq!(at("0"), KEEP_ALIVE, "0 turns the timeout off");
    assert_eq!(at("soon"), KEEP_ALIVE);
}

/// A server runs the compilers in the sandbox it was started in, so the next
/// run of the agent needs one of its own.
#[tokio::test]
async fn a_server_of_an_earlier_run_is_not_reused() {
    let Some(s) = RealSccache::new(&[("SCCACHE_IDLE_TIMEOUT", "5")]) else {
        return;
    };
    drop(hold_for("cargo build", &s.env).await);
    assert!(s.is_up());
    cut_off_previous(s.dir.path());
    assert!(!s.is_up(), "the old server is still reachable");
    drop(hold_for("cargo build", &s.env).await);
    assert!(s.is_up(), "no new server");
}

#[tokio::test]
async fn a_non_build_command_starts_nothing() {
    let d = tempfile::tempdir().unwrap();
    let sock = d.path().join("s.sock");
    let e = env(&[("SCCACHE_SERVER_UDS", &sock.to_string_lossy())]);
    assert!(hold_for("ls", &e).await.is_none());
    assert!(!sock.exists());
}
