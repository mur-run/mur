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
    let hold = hold_every(Duration::from_secs(1), "cargo build", &s.env).await;
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert!(s.is_up(), "the server exited during the build");
    drop(hold);
    let dropped = std::time::Instant::now();
    while s.is_up() && dropped.elapsed() < Duration::from_secs(30) {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(!s.is_up(), "the server was kept up after the build");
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
