//! `mur workflow run` on a real terminal: nothing an earlier step prints may
//! restyle or hide the approval prompt of a later one.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Conceal: a terminal draws everything after it as blanks.
const HIDE: &str = "\u{1b}[8m";
const ASKS: &str = "Run it?";
const LIMIT: Duration = Duration::from_secs(60);

/// Both ends of a new terminal. `None` where no PTY can be allocated (an agent
/// sandbox without the grant), except on CI, where that fails the test.
fn terminal() -> Option<(File, OwnedFd)> {
    match mur_pty::open_local(24, 200) {
        Ok(pty) => Some((File::from(pty.master), pty.slave)),
        Err(e) => {
            assert!(
                std::env::var_os("MUR_TEST_REQUIRE_SANDBOX").is_none_or(|v| v != "1"),
                "no PTY can be allocated here: {e}"
            );
            eprintln!("skip: cannot allocate a PTY here: {e}");
            None
        }
    }
}

/// What the terminal received from a run of `first`, then a step that needs
/// approval and is answered `y`. Panics unless that answer ran the step.
fn screen(mut first: serde_json::Value, args: &[&str]) -> Option<String> {
    let (mut ours, theirs) = terminal()?;
    let home = tempfile::tempdir().unwrap();
    let mur_home = home.path().join(".mur");
    let dir = mur_home.join("skills/demo");
    std::fs::create_dir_all(&dir).unwrap();
    first["description"] = "first".into();
    let last = serde_json::json!({
        "id": "last", "description": "final", "command": "touch ran",
        "needs_approval": true, "depends_on": [first["id"]],
    });
    let skill = serde_json::json!({
        "name": "demo", "version": "1.0.0", "publisher": "human:test",
        "description": "d", "category": "workflow",
        "content": { "abstract": "a", "context": "c", "procedure": { "steps": [first, last] } },
    });
    std::fs::write(dir.join("skill.yaml"), skill.to_string()).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_mur"))
        .args(["workflow", "run", "demo"])
        .args(args)
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("MUR_HOME", &mur_home)
        .stdin(Stdio::from(theirs.try_clone().unwrap()))
        .stdout(Stdio::from(theirs.try_clone().unwrap()))
        .stderr(Stdio::from(theirs))
        .spawn()
        .unwrap();

    let mut answers = ours.try_clone().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        // The read fails or ends once the child has closed the terminal.
        while let Ok(n @ 1..) = ours.read(&mut buf) {
            if tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let (mut seen, mut answered) = (Vec::new(), false);
    let end = Instant::now() + LIMIT;
    while let Ok(bytes) = rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
        seen.extend(bytes);
        if !answered && String::from_utf8_lossy(&seen).contains(ASKS) {
            answers.write_all(b"y\n").unwrap();
            answered = true;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    let seen = String::from_utf8_lossy(&seen).into_owned();
    assert!(home.path().join("ran").exists(), "{seen:?}");
    Some(seen)
}

#[test]
fn nothing_a_step_prints_can_hide_the_next_approval_prompt() {
    let id = format!("a{HIDE}");
    for first in [
        serde_json::json!({ "id": "a", "command": r"printf 'hi\033[8m'" }),
        serde_json::json!({ "id": "a", "command": r"printf 'hi\033[8m' >&2" }),
        serde_json::json!({ "id": id, "command": "echo hi" }),
        serde_json::json!({ "id": id, "command": "exit 3", "on_failure": "skip" }),
        serde_json::json!({ "id": id }),
        serde_json::json!({ "id": "a", "delegate_to": format!("bob{HIDE}") }),
    ] {
        let Some(seen) = screen(first.clone(), &[]) else {
            return;
        };
        assert!(!seen.contains(HIDE), "{first}: {seen:?}");
        // The prompt starts on a line of its own.
        assert!(
            seen.contains("\n  Step last needs approval"),
            "{first}: {seen:?}"
        );
        assert!(seen.contains(ASKS), "{first}: {seen:?}");
    }
}

#[test]
fn a_run_that_asks_nothing_prints_step_output_as_it_is() {
    let first = serde_json::json!({ "id": "a", "command": r"printf 'hi\033[8m'" });
    if let Some(seen) = screen(first, &["--yes"]) {
        assert!(seen.contains(&format!("hi{HIDE}")), "{seen:?}");
        assert!(!seen.contains(ASKS), "{seen:?}");
    }
}
