use super::*;

const REQUIRE_SANDBOX_ENV: &str = "MUR_TEST_REQUIRE_SANDBOX";

/// A pair, or `None` where this process may not allocate one (an agent
/// sandbox without the PTY grant). Callers skip rather than fail then, except
/// on CI, where [`REQUIRE_SANDBOX_ENV`] makes a missing PTY a failure: nextest
/// hides skip messages, so a silent pass would look like coverage.
fn pair() -> Option<mur_pty::PtyPair> {
    match mur_pty::open_local(24, 80) {
        Ok(p) => Some(p),
        Err(e) => {
            assert!(
                std::env::var_os(REQUIRE_SANDBOX_ENV).is_none_or(|v| v != "1"),
                "{REQUIRE_SANDBOX_ENV}=1 but no PTY can be allocated here: {e}"
            );
            eprintln!("skip: cannot allocate a PTY here: {e}");
            None
        }
    }
}

fn sh(script: &str) -> Vec<String> {
    vec!["sh".into(), "-c".into(), script.into()]
}

fn run_sh(script: &str, input: &[u8], timeout: Duration) -> Option<(i32, String)> {
    let mut out = Vec::new();
    let code = run(pair()?, &sh(script), input, timeout, &mut out).unwrap();
    Some((code, String::from_utf8_lossy(&out).into_owned()))
}

const LONG: Duration = Duration::from_secs(20);

#[test]
fn the_program_sees_a_terminal_on_all_three_fds() {
    let Some((code, out)) = run_sh("[ -t 0 ] && [ -t 1 ] && [ -t 2 ] && tty", b"", LONG) else {
        return;
    };
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("/dev/"), "{out}");
}

#[test]
fn input_is_typed_into_the_program() {
    let Some((code, out)) = run_sh("read line; echo \"got:$line\"", b"hello\n", LONG) else {
        return;
    };
    assert_eq!(code, 0, "{out}");
    // The terminal echoes the typed line, then the program answers.
    assert!(out.contains("got:hello"), "{out}");
}

#[test]
fn exit_status_passes_through() {
    let Some((code, _)) = run_sh("exit 7", b"", LONG) else {
        return;
    };
    assert_eq!(code, 7);
}

#[test]
fn a_signal_death_maps_to_128_plus_the_signal() {
    let Some((code, _)) = run_sh("kill -TERM $$", b"", LONG) else {
        return;
    };
    assert_eq!(code, SIGNAL_EXIT_BASE + libc::SIGTERM);
}

#[test]
fn a_program_past_its_timeout_is_killed() {
    let started = Instant::now();
    let Some((code, _)) = run_sh("sleep 30", b"", Duration::from_millis(300)) else {
        return;
    };
    assert_eq!(code, TIMEOUT_EXIT);
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn the_program_has_its_own_session_with_the_pty_as_controlling_tty() {
    // `/dev/tty` opens only when the process has a controlling terminal.
    let Some((code, out)) = run_sh("echo ok > /dev/tty", b"", LONG) else {
        return;
    };
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("ok"), "{out}");
}

#[test]
fn a_missing_program_is_an_error_not_a_hang() {
    let Some(p) = pair() else {
        return;
    };
    let mut out = Vec::new();
    let err = run(
        p,
        &["/nonexistent/mur-pty-test".to_string()],
        b"",
        LONG,
        &mut out,
    );
    assert!(err.is_err());
}

/// An `out` that takes `delay` per write, like a pipe nobody reads quickly.
struct Slow {
    delay: Duration,
    bytes: usize,
}

impl Write for Slow {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        std::thread::sleep(self.delay);
        self.bytes += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Generous slack over the configured bound for a loaded CI box; a
/// regression (no deadline) runs until the outer test harness kills it.
const SLACK: Duration = Duration::from_secs(5);

#[test]
fn continuous_output_into_a_slow_consumer_still_times_out() {
    let Some(p) = pair() else {
        return;
    };
    let timeout = Duration::from_millis(500);
    let mut out = Slow {
        delay: Duration::from_millis(5),
        bytes: 0,
    };
    let started = Instant::now();
    let code = run(p, &sh("yes mur-pty-flood"), b"", timeout, &mut out).unwrap();
    let took = started.elapsed();
    assert_eq!(code, TIMEOUT_EXIT);
    assert!(
        took < timeout + 2 * DRAIN_AFTER_EXIT + SLACK,
        "timeout not enforced under sustained output: took {took:?}"
    );
}

#[test]
fn a_slow_consumer_throttles_the_program_instead_of_buffering() {
    let Some(p) = pair() else {
        return;
    };
    // `yes` alone can produce gigabytes in a second; with a bounded queue
    // the transcript is limited by how fast `out` drains, not by RAM.
    let delay = Duration::from_millis(10);
    let timeout = Duration::from_millis(500);
    let mut out = Slow { delay, bytes: 0 };
    let code = run(p, &sh("yes mur-pty-flood"), b"", timeout, &mut out).unwrap();
    assert_eq!(code, TIMEOUT_EXIT);
    let writes_possible =
        ((timeout + 2 * DRAIN_AFTER_EXIT + SLACK).as_millis() / delay.as_millis()) as usize;
    let ceiling = (writes_possible + QUEUED_CHUNKS) * CHUNK;
    assert!(
        out.bytes <= ceiling,
        "copied {} bytes, more than a bounded queue allows ({ceiling})",
        out.bytes
    );
}

#[test]
fn a_surviving_descendant_that_keeps_writing_does_not_hold_the_run() {
    let Some(p) = pair() else {
        return;
    };
    // The program exits at once; its background child keeps the slave open
    // and writes forever. Without an absolute drain deadline every chunk
    // would restart the wait.
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("descendant.pid");
    let script = format!(
        "(trap '' HUP; while :; do echo still-here; sleep 0.01; done) & echo $! > '{}'; exit 3",
        pidfile.display()
    );
    let mut out = Vec::new();
    let started = Instant::now();
    let code = run(p, &sh(&script), b"", LONG, &mut out).unwrap();
    let took = started.elapsed();
    if let Some(pid) = std::fs::read_to_string(&pidfile)
        .ok()
        .and_then(|s| s.trim().parse::<libc::pid_t>().ok())
    {
        // SAFETY: the descendant this test started; don't leak it.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    assert_eq!(code, 3);
    assert!(
        took < DRAIN_AFTER_EXIT + SLACK,
        "runner waited {took:?} on a descendant after the program exited"
    );
}
