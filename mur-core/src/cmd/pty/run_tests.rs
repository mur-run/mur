use super::*;

/// A pair, or `None` where this process may not allocate one (an agent
/// sandbox without the PTY grant). Callers skip rather than fail then.
fn pair() -> Option<mur_pty::PtyPair> {
    match mur_pty::open_local(24, 80) {
        Ok(p) => Some(p),
        Err(e) => {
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
