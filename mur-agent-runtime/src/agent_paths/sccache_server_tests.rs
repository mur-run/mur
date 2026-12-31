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
    ] {
        assert!(wants_server(c), "{c}");
    }
}

#[test]
fn other_commands_do_not() {
    for c in ["ls -la", "git log -1", "echo cargo-ish", "cat Cargo.toml"] {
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

/// The real sccache on a socket of its own. Stopped on drop, so a failed
/// assertion does not leave a server behind.
struct RealSccache {
    dir: tempfile::TempDir,
    env: Vec<(String, String)>,
}

impl RealSccache {
    /// `None` where sccache is not installed; the test is then skipped.
    fn new(extra: &[(&str, &str)]) -> Option<Self> {
        let path = std::env::var("PATH").ok()?;
        if !std::env::split_paths(&path).any(|d| d.join("sccache").is_file()) {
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
    tokio::time::sleep(most_of_the_timeout).await;
    drop(hold_for("cargo build", &s.env).await);
    tokio::time::sleep(most_of_the_timeout).await;
    assert!(s.is_up(), "the server exited on the timer of its start");
}

/// The first compile can come later than the idle timeout (#3353).
#[tokio::test]
async fn a_held_server_outlives_its_idle_timeout() {
    let Some(s) = RealSccache::new(&[("SCCACHE_IDLE_TIMEOUT", "4")]) else {
        return;
    };
    let hold = hold_for("cargo build", &s.env).await;
    let first = s.socket_made_at();
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert!(s.is_up(), "the server exited during the build");
    assert_eq!(
        s.socket_made_at(),
        first,
        "the server was replaced mid-build"
    );
    drop(hold);
    let dropped = std::time::Instant::now();
    while s.is_up() && dropped.elapsed() < Duration::from_secs(30) {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(!s.is_up(), "the server was kept up after the build");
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
    use std::os::unix::fs::PermissionsExt;
    let Some(mut s) = RealSccache::new(&[]) else {
        return;
    };
    let path = last_value(&s.env, "PATH").unwrap().to_owned();
    let real = std::env::split_paths(&path)
        .map(|d| d.join("sccache"))
        .find(|p| p.is_file())
        .unwrap();
    // Next to the test binary: an agent's sandbox may refuse to run a script
    // from the temp dir.
    let exe = std::env::current_exe().unwrap();
    let bin = tempfile::tempdir_in(exe.parent().unwrap()).unwrap();
    let slow = bin.path().join("sccache");
    let delay = (REQUEST_TIMEOUT + Duration::from_secs(1)).as_secs();
    let script = format!(
        "#!/usr/bin/env bash\n[ \"$1\" = --start-server ] && sleep {delay}\nexec '{}' \"$@\"\n",
        real.display()
    );
    std::fs::write(&slow, script).unwrap();
    std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
    s.env.push((
        "PATH".to_string(),
        format!("{}:{path}", bin.path().display()),
    ));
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
    assert!(t0.elapsed() < START_TIMEOUT, "waited {:?}", t0.elapsed());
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
