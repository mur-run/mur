//! The broker's spawn/handshake path, and fd inheritance into children.
//!
//! The real helper is this test binary re-exec'd: `spawn` appends
//! `pty-broker <fd>` to the command, which libtest takes as one more filter
//! (matching nothing), and the child test finds them in its argv.

use super::*;
use std::process::Command;

const BROKER_CHILD_ENV: &str = "MUR_PTY_BROKER_TEST_CHILD";
const CLIENT_CHILD_ENV: &str = "MUR_PTY_CLIENT_TEST_CHILD";

/// Distinct, non-zero: a `--exact` filter that matched nothing exits 0.
const CLIENT_OPENED: i32 = 51;
const CLIENT_NO_BROKER: i32 = 52;
const CLIENT_REFUSED: i32 = 53;
/// The broker answered, but this environment cannot allocate a PTY.
const CLIENT_NO_PTY: i32 = 54;

/// No PTY to be had: skip, unless CI says this runner must have one.
pub(in crate::sandbox) fn skip_no_pty(why: &str) {
    const REQUIRE_SANDBOX_ENV: &str = "MUR_TEST_REQUIRE_SANDBOX";
    assert!(
        std::env::var_os(REQUIRE_SANDBOX_ENV).is_none_or(|v| v != "1"),
        "{REQUIRE_SANDBOX_ENV}=1 but {why}"
    );
    eprintln!("skip: {why}");
}

fn sh(script: &str) -> Command {
    let mut c = Command::new("sh");
    c.args(["-c", script]);
    c
}

/// This test binary, filtered to the one test `name` (module-relative).
fn reexec(name: &str, env: &str) -> Command {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(env, "1");
    c
}

fn test_name(full: &str) -> &str {
    full.split_once("::").map_or(full, |(_, rest)| rest)
}

#[test]
fn handshake_after_noise_returns_the_child() {
    let (broker_end, _client) = mur_pty::socket::message_pair().unwrap();
    let mut child = spawn(
        sh(&format!("printf 'noise ... '; echo {READY}")),
        broker_end,
    )
    .unwrap();
    let _ = child.wait();
}

#[test]
fn a_broker_that_exits_is_reaped_and_its_status_reported() {
    let (broker_end, _client) = mur_pty::socket::message_pair().unwrap();
    let child = spawn(sh(&format!("echo {READY}; exit 7")), broker_end).unwrap();
    let pid = libc::pid_t::try_from(child.id()).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let thread = reap(child, move |status| tx.send(status).unwrap()).unwrap();
    let status = rx.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(status.code(), Some(7));
    thread.join().unwrap();
    // SAFETY: waitpid on a pid that was our child; ECHILD = already reaped.
    let ret = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
    assert_eq!(ret, -1, "the broker was left unreaped");
}

#[test]
fn helper_that_dies_before_its_handshake_is_an_error() {
    let (broker_end, _client) = mur_pty::socket::message_pair().unwrap();
    let err = spawn(sh("echo not-ready; exit 3"), broker_end).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "{err}");
    // The helper's last line is its reason; the log is useless without it.
    assert!(err.to_string().contains("not-ready"), "{err}");
}

#[test]
fn helper_that_never_answers_is_killed_at_the_deadline() {
    let (broker_end, _client) = mur_pty::socket::message_pair().unwrap();
    let begun = Instant::now();
    let err = spawn_within(
        sh("echo $$; exec sleep 60"),
        broker_end,
        Duration::from_millis(300),
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
    assert!(begun.elapsed() < Duration::from_secs(30), "{err}");
    // Reaped with the signal we sent, so no stuck helper is left behind.
    assert!(err.to_string().contains("signal: 9"), "{err}");
}

#[test]
fn helper_inherits_none_of_the_runtime_environment() {
    // cargo and nextest always export this, so inheriting would show it.
    assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
    let out = helper_command("/usr/bin/env".into()).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
}

#[test]
fn helper_receives_the_broker_end_but_the_parent_copy_stays_cloexec() {
    let (broker_end, client) = mur_pty::socket::message_pair().unwrap();
    let raw = broker_end.as_raw_fd();
    // `$1` is the fd number `spawn` appended; the helper proves it is open.
    let mut child = spawn(
        sh(&format!(
            "[ -e /dev/fd/$1 ] && [ \"$1\" = {raw} ] && echo {READY}"
        )),
        broker_end,
    )
    .unwrap();
    let _ = child.wait();
    // The client end was never handed to that child.
    let flags = unsafe { libc::fcntl(client.as_raw_fd(), libc::F_GETFD) };
    assert!(flags & libc::FD_CLOEXEC != 0);
}

#[test]
fn bad_argv_is_refused_before_serving() {
    for argv in [
        vec!["rt", SUBCOMMAND],
        vec!["rt", SUBCOMMAND, "x"],
        vec!["rt", SUBCOMMAND, "1"],
        // A valid number that is not a socket.
        vec!["rt", SUBCOMMAND, "999"],
    ] {
        let argv: Vec<String> = argv.into_iter().map(String::from).collect();
        assert!(serve_from_argv(&argv).is_err(), "{argv:?}");
    }
}

/// Child half of the round trip: serve as the real broker.
fn broker_child() -> ! {
    let args: Vec<String> = std::env::args().collect();
    let i = args
        .iter()
        .position(|a| a == SUBCOMMAND)
        .expect("subcommand");
    let argv = vec!["rt".to_string(), args[i].clone(), args[i + 1].clone()];
    std::process::exit(match serve_from_argv(&argv) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("broker child: {e}");
            1
        }
    });
}

/// Kills and reaps a real broker when the test ends, passing or not. Without
/// it the broker outlives the test: outside Linux it only notices that its
/// client is gone at its next idle check, seconds later.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Start this test binary as the real broker. Keep the guard alive for as long
/// as the broker is needed.
fn start_real_broker() -> (Installed, KillOnDrop) {
    let name = test_name(concat!(module_path!(), "::real_broker_round_trip"));
    let mut installed = start(Ok(reexec(name, BROKER_CHILD_ENV))).unwrap();
    let child = installed.child.get_mut().unwrap().take().unwrap();
    (installed, KillOnDrop(child))
}

#[test]
fn real_broker_round_trip() {
    if std::env::var_os(BROKER_CHILD_ENV).is_some() {
        broker_child();
    }
    let (installed, _broker) = start_real_broker();
    let client = mur_pty::Client::from_fd(installed.client);
    match client.open(24, 80) {
        Ok(pair) => assert!(pair.pts.starts_with("/dev/"), "{}", pair.pts),
        // Local runs inside an agent sandbox without a PTY grant cannot
        // allocate at all; the round trip itself still completed.
        Err(mur_pty::PtyError::Refused(mur_pty::ErrorCode::Io)) => {
            skip_no_pty("this environment cannot allocate a PTY");
        }
        Err(e) => panic!("broker round trip: {e}"),
    }
}

/// Child half of the inheritance tests: ask the broker named by the env.
fn client_child() -> ! {
    let code = match mur_pty::Client::from_env() {
        Err(_) => CLIENT_NO_BROKER,
        Ok(c) => match c.open(24, 80) {
            Ok(_) => CLIENT_OPENED,
            Err(mur_pty::PtyError::Refused(mur_pty::ErrorCode::Io)) => CLIENT_NO_PTY,
            Err(_) => CLIENT_REFUSED,
        },
    };
    std::process::exit(code);
}

#[test]
fn armed_children_reach_the_broker_and_others_do_not() {
    if std::env::var_os(CLIENT_CHILD_ENV).is_some() {
        client_child();
    }
    let name = test_name(concat!(
        module_path!(),
        "::armed_children_reach_the_broker_and_others_do_not"
    ));
    let (installed, _broker) = start_real_broker();
    let fd = installed.client.as_raw_fd();
    assert!(INSTALLED.set(installed).is_ok(), "installed twice");
    assert_eq!(client_fd(), Some(fd));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let armed = rt.block_on(async {
        let mut cmd = tokio::process::Command::from(reexec(name, CLIENT_CHILD_ENV));
        arm_child(&mut cmd);
        cmd.status().await.unwrap().code()
    });
    // Either answer came from the broker, which is what this test is about.
    if armed == Some(CLIENT_NO_PTY) {
        skip_no_pty("the broker cannot allocate a PTY for the armed child");
    } else {
        assert_eq!(
            armed,
            Some(CLIENT_OPENED),
            "bash child must reach the broker"
        );
    }

    // An unarmed child (an MCP server) told the number still gets nothing:
    // the fd is close-on-exec, so the locator names a closed fd.
    let unarmed = reexec(name, CLIENT_CHILD_ENV)
        .env(mur_pty::BROKER_FD_ENV, fd.to_string())
        .status()
        .unwrap()
        .code();
    assert_eq!(
        unarmed,
        Some(CLIENT_NO_BROKER),
        "fd leaked to an unarmed child"
    );
}
