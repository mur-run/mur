//! `mur pty start/send/capture/wait/list/stop` through the real binary.
//! Tests skip where no PTY can be allocated (an agent sandbox without the
//! grant), except on CI, where `MUR_TEST_REQUIRE_SANDBOX=1` makes that fail.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BUDGET: Duration = Duration::from_secs(20);
const TIMEOUT_EXIT: i32 = 124;

struct Env {
    tmp: TempDir,
}

impl Drop for Env {
    fn drop(&mut self) {
        // A failed assertion must not leave a holder behind.
        for name in ["s", "t"] {
            let _ = self.cmd(&["stop", name]).output();
        }
    }
}

impl Env {
    fn new() -> Option<Self> {
        if let Err(e) = mur_pty::open_local(24, 80) {
            assert!(
                std::env::var_os("MUR_TEST_REQUIRE_SANDBOX").is_none_or(|v| v != "1"),
                "no PTY can be allocated here: {e}"
            );
            eprintln!("skip: cannot allocate a PTY here: {e}");
            return None;
        }
        // Short: the socket path has to fit in `sun_path`.
        let tmp = tempfile::Builder::new()
            .prefix("p")
            .tempdir_in("/tmp")
            .unwrap();
        Some(Self { tmp })
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mur"));
        c.arg("pty")
            .args(args)
            .env("TMPDIR", self.tmp.path())
            .env("MUR_HOME", self.tmp.path().join("mur"))
            .env_remove(mur_pty::BROKER_FD_ENV)
            .env_remove(mur_pty::LIFELINE_FD_ENV)
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(o.status.success(), "{args:?}: {o:?}");
        String::from_utf8(o.stdout).unwrap()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.tmp.path().join(mur_pty::SESSION_DIR).join(name)
    }
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < BUDGET, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_session_is_driven_across_separate_commands() {
    let Some(e) = Env::new() else { return };
    e.ok(&["start", "s", "--", "sh"]);
    assert!(e.ok(&["list"]).starts_with("s\trunning\tsh"));
    // The answer is computed, so the echoed command cannot satisfy the wait.
    e.ok(&["send", "s", "echo n=$((40+2)); tty", "Enter"]);
    e.ok(&["wait", "s", "--for", "^n=42$"]);
    e.ok(&["wait", "s", "--for", "^/dev/"]);
    assert!(e.ok(&["capture", "s"]).contains("n=42"));
    assert!(e.ok(&["capture", "s", "--raw"]).contains("n=42\r\n"));

    // C-c reaches the foreground job, and the shell survives it.
    e.ok(&["send", "s", "sleep 1000", "Enter"]);
    e.ok(&["send", "s", "C-c"]);
    e.ok(&["send", "s", "echo m=$((50+1))", "Enter"]);
    e.ok(&["wait", "s", "--for", "^m=51$"]);

    let dup = e.run(&["start", "s", "--", "sh"]);
    assert!(!dup.status.success());
    assert!(String::from_utf8_lossy(&dup.stderr).contains("already open"));

    e.ok(&["stop", "s"]);
    assert_eq!(e.ok(&["list"]), "");
    assert!(!e.file("s.token").exists() && !e.file("s.sock").exists());
    // The name is free again.
    e.ok(&["start", "s", "--", "sh"]);
}

#[test]
fn wait_tells_a_timeout_from_an_exit() {
    let Some(e) = Env::new() else { return };
    e.ok(&["start", "s", "--", "sh", "-c", "read x; exit 7"]);
    let o = e.run(&["wait", "s", "--for", "never", "--timeout", "1s"]);
    assert_eq!(o.status.code(), Some(TIMEOUT_EXIT), "{o:?}");
    e.ok(&["send", "s", "Enter"]);
    let o = e.run(&["wait", "s", "--for", "never"]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("status 7"));
    // Still readable after the exit, but no longer typeable.
    assert!(e.ok(&["list"]).contains("exited 7"));
    assert!(!e.run(&["send", "s", "x"]).status.success());
}

#[test]
fn a_program_that_cannot_start_is_reported_and_leaves_no_session() {
    let Some(e) = Env::new() else { return };
    let o = e.run(&["start", "s", "--", "/nonexistent/program"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("/nonexistent/program"));
    assert!(!e.file("s.token").exists() && !e.file("s.sock").exists());
}

#[test]
fn a_request_without_the_token_is_refused() {
    let Some(e) = Env::new() else { return };
    e.ok(&["start", "s", "--", "sh"]);
    let mode = |f: &str| std::fs::metadata(e.file(f)).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode("s.token"), mode("")), (0o600, 0o700));

    let ask = |token: &str| {
        let mut sock = UnixStream::connect(e.file("s.sock")).unwrap();
        // The write side stays open: the newline alone ends a request (#3243).
        writeln!(sock, r#"{{"token":"{token}","op":"stop"}}"#).unwrap();
        let mut out = String::new();
        sock.read_to_string(&mut out).unwrap();
        out
    };
    let token = std::fs::read_to_string(e.file("s.token")).unwrap();
    let near = format!("{}{}", &token[1..], &token[..1]);
    for bad in ["", "x", &token[1..], &near] {
        if bad != token {
            assert!(ask(bad).contains("refused"));
        }
    }
    assert!(e.ok(&["list"]).contains("running"), "a refused stop ran");
    // Control: the same bytes with the real token do work.
    assert!(!ask(&token).contains("refused"));
    until("stop", || !e.file("s.sock").exists());
}

/// The agent going away closes its lifeline; the program, a job it put in
/// its own process group, and the session's files must all go with it.
#[test]
fn a_session_ends_when_its_lifeline_closes() {
    let Some(e) = Env::new() else { return };
    let (read, write) = std::io::pipe().unwrap();
    let fd = read.as_raw_fd();
    // Wide, so the typed line is not wrapped in the middle of a match.
    let mut start = e.cmd(&["start", "s", "--cols", "250", "--", "sh"]);
    start.env(mur_pty::LIFELINE_FD_ENV, fd.to_string());
    // SAFETY: fcntl only, on the child's fd table.
    unsafe {
        start.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    assert!(start.status().unwrap().success());
    // `set -m` gives the job its own group; `trap` makes it ignore SIGHUP.
    let pids = e.tmp.path().join("pids");
    let line = format!(
        "set -m; (trap '' HUP; sleep 1000) & echo $$ $! > {}",
        pids.display()
    );
    e.ok(&["send", "s", &line, "Enter", "fg", "Enter"]);
    let mut found = Vec::new();
    until("pids", || {
        let text = std::fs::read_to_string(&pids).unwrap_or_default();
        found = text
            .split_whitespace()
            .filter_map(|p| p.parse().ok())
            .collect();
        found.len() == 2
    });
    assert!(found.iter().all(|p| alive(*p)) && e.file("s.sock").exists());
    // `fg` needs a moment to make the job the foreground one.
    e.ok(&[
        "wait",
        "s",
        "--for",
        "sleep 1000[^\\n]*\\n(.*\\n)*.*sleep 1000",
    ]);

    drop(write);
    until("the session to end", || {
        found.iter().all(|p| !alive(*p)) && !e.file("s.sock").exists()
    });
    assert!(!e.file("s.token").exists());
}

#[test]
fn a_lifeline_that_did_not_reach_us_is_an_error() {
    let Some(e) = Env::new() else { return };
    let o = e
        .cmd(&["start", "s", "--", "sh"])
        .env(mur_pty::LIFELINE_FD_ENV, "250")
        .output()
        .unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("outlive"));
}

#[test]
fn a_killed_holder_does_not_block_its_name() {
    let Some(e) = Env::new() else { return };
    e.ok(&["start", "s", "--", "sh", "-c", "echo ppid=$PPID; read x"]);
    e.ok(&["wait", "s", "--for", "ppid=\\d+"]);
    let text = e.ok(&["capture", "s"]);
    let holder: i32 = text.trim().strip_prefix("ppid=").unwrap().parse().unwrap();
    // SAFETY: the holder this test started.
    assert_eq!(unsafe { libc::kill(holder, libc::SIGKILL) }, 0);
    until("the holder to die", || !alive(holder));
    assert_eq!(e.ok(&["list"]), "");
    e.ok(&["start", "s", "--", "sh"]);
    assert!(e.ok(&["list"]).contains("running"));
}

#[test]
fn bad_names_never_reach_the_filesystem() {
    let Some(e) = Env::new() else { return };
    for name in ["../x", "a/b", "", "a.b", &"n".repeat(33)] {
        let o = e.run(&["start", name, "--", "sh"]);
        assert!(!o.status.success(), "{name:?}");
    }
    assert!(!e.file("").exists());
}
