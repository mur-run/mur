//! A Noise peer's `trusted_peers[].name` is the identity its submitted tasks
//! are filed under (`noise:<name>`). Two keys sharing a name would share that
//! identity and could read or cancel each other's tasks, so a runtime with
//! TCP enabled must refuse to start on such a list rather than serve it.
//!
//! `resolve_noise_peers` has its own unit tests; this drives the real binary,
//! because what matters is that startup actually stops — a validator that is
//! written but never consulted would pass those unit tests.

use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use mur_common::identity::AgentIdentity;
use tempfile::TempDir;

const AGENT: &str = "agent_t";

/// The fixture's own outbound mode; the refusal cases run under it.
const FIXTURE_OUTBOUND: &str = "restricted";

/// The stdio fixture with TCP switched on. `:0` passes the entitlement gate
/// only if port 0 is declared. That gate runs before the listener binds; the
/// trusted_peers check runs after it (the bind moved before the seal, #2890),
/// so a refused start does bind an ephemeral loopback port and releases it on
/// exit — `:0` keeps that from ever colliding with anything.
fn profile_with_peers(peers: &[(&str, String)], outbound: &str) -> String {
    let mut v: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(include_str!("fixtures/profile_stdio.yaml")).unwrap();
    v["transport"]["tcp"] =
        serde_yaml_ng::from_str("{ enabled: true, bind: \"127.0.0.1:0\" }").unwrap();
    v["entitlements"]["network"]["inbound"]["ports"] = serde_yaml_ng::from_str("[0]").unwrap();
    // Sandbox enforcement is not under test here, and a nested sandbox (an
    // agent running this suite) cannot apply its own; without this the run
    // would stop at the sandbox check and never reach the TCP one.
    v["entitlements"]["fail_closed_on_sandbox_error"] = serde_yaml_ng::Value::Bool(false);
    // Every mode but `unrestricted` makes Landlock handle all of AccessNet
    // with only ConnectTcp granted, so on Linux a TCP bind after the seal
    // gets EACCES. The listener binds before the seal (#2890); the control
    // runs under each mode to hold that.
    v["entitlements"]["network"]["outbound"]["mode"] =
        serde_yaml_ng::Value::String(outbound.into());
    v["trusted_peers"] = serde_yaml_ng::Value::Sequence(
        peers
            .iter()
            .map(|(name, key)| {
                serde_yaml_ng::from_str(&format!(
                    "{{ name: \"{name}\", pubkey_multibase: \"{key}\" }}"
                ))
                .unwrap()
            })
            .collect(),
    );
    serde_yaml_ng::to_string(&v).unwrap()
}

/// How long the control waits for the listener before calling it a failure.
const LISTENER_DEADLINE: Duration = Duration::from_secs(30);

/// How long a profile that must be refused gets to exit on its own. A runtime
/// that skipped the check would bind and keep running, so without a bound the
/// regression this suite guards against would hang it instead of failing it.
const REFUSAL_DEADLINE: Duration = Duration::from_secs(30);

/// How often the refusal wait polls for exit.
const EXIT_POLL: Duration = Duration::from_millis(50);

/// A runtime command over a fresh `MUR_HOME`. The `TempDir` must outlive the
/// process, so it is handed back alongside the command.
fn command(peers: &[(&str, String)], outbound: &str) -> (TempDir, Command) {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("agents").join(AGENT);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("profile.yaml"),
        profile_with_peers(peers, outbound),
    )
    .unwrap();
    std::fs::write(home.join("sys_prompt.md"), "You are a test.").unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mur-agent-runtime"));
    cmd.env("MUR_HOME", tmp.path())
        .args(["--profile", AGENT, "start"])
        .stdin(Stdio::null());
    (tmp, cmd)
}

/// Run to exit. Only for profiles that must be refused: the check fires before
/// the listener is served, so the process ends on its own. One still running at
/// `REFUSAL_DEADLINE` is killed and fails the test with its stderr so far.
fn start(peers: &[(&str, String)]) -> std::process::Output {
    let (_tmp, mut cmd) = command(peers, FIXTURE_OUTBOUND);
    let mut child = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn runtime");
    // Drain stderr on its own thread so a chatty runtime cannot block on a
    // full pipe while we wait for it to exit.
    let mut pipe = child.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + REFUSAL_DEADLINE;
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll runtime") {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(EXIT_POLL);
    };
    let stderr = reader.join().expect("stderr reader");
    let Some(status) = status else {
        panic!(
            "runtime was still running after {REFUSAL_DEADLINE:?}; it must refuse to start.\nstderr:\n{}",
            String::from_utf8_lossy(&stderr)
        );
    };
    std::process::Output {
        status,
        stdout: Vec::new(),
        stderr,
    }
}

fn key() -> String {
    AgentIdentity::generate().public_key_multibase()
}

fn assert_refused(out: &std::process::Output, needle: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "runtime must refuse to start; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("TCP transport misconfigured") && stderr.contains(needle),
        "stderr must name the misconfiguration ({needle}):\n{stderr}"
    );
    assert!(
        !stderr.contains("TCP Noise listener at"),
        "listener must not come up:\n{stderr}"
    );
}

#[test]
fn two_keys_sharing_a_name_refuse_to_start() {
    let out = start(&[("bridge", key()), ("bridge", key())]);
    assert_refused(&out, "bridge");
}

#[test]
fn an_empty_peer_name_refuses_to_start() {
    let out = start(&[("", key())]);
    assert_refused(&out, "empty");
}

/// The control: the same profile with distinct names gets past the check and
/// binds. Without it, the refusals above could be any other startup failure.
#[test]
fn distinct_peer_names_bring_the_listener_up() {
    assert_listener_comes_up(FIXTURE_OUTBOUND);
}

/// #2890: these modes all hand Landlock the bind right and grant none of it.
#[test]
fn listener_comes_up_under_proxy_only_outbound() {
    assert_listener_comes_up("proxyonly");
}

#[test]
fn listener_comes_up_under_off_outbound() {
    assert_listener_comes_up("off");
}

#[test]
fn listener_comes_up_under_unrestricted_outbound() {
    assert_listener_comes_up("unrestricted");
}

/// A runtime whose listener is up does not exit on stdin EOF, so this watches
/// stderr for the bind line and kills the process itself, with a deadline so a
/// runtime that never binds fails the test instead of hanging it.
fn assert_listener_comes_up(outbound: &str) {
    let (_tmp, mut cmd) = command(&[("bridge-a", key()), ("bridge-b", key())], outbound);
    let mut child = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn runtime");
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + LISTENER_DEADLINE;
    let mut seen = Vec::new();
    let came_up = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(line) if line.contains("TCP Noise listener at") => break true,
            Ok(line) => seen.push(line),
            // Timeout, or the runtime exited and closed stderr.
            Err(_) => break false,
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    let seen = seen.join("\n");
    assert!(
        came_up,
        "listener must come up under outbound `{outbound}`:\n{seen}"
    );
    assert!(!seen.contains("TCP transport misconfigured"), "{seen}");
}
