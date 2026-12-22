//! Spec 2026-12-06 PR-2 test plan: with `pty`, a `mur` consent prompt run
//! inside `script(1)` refuses ("nobody can answer"), proving D3 holds under a
//! real PTY on the real seal path.
//!
//! Both runs feed `yes` through `script` to `mur agent perm allow-pty`, whose
//! stdin, stdout and stderr are then the PTY slave. The unsealed run is the
//! control: there the same `yes` must reach the prompt and grant, or the
//! sealed refusal proves nothing. The sealed run re-execs this test binary,
//! seals it with `apply_macos` and a `pty: true` policy, then runs the same
//! command; the grant must be refused with the no-terminal message and the
//! profile left unchanged. Sealing is irreversible, hence the re-exec. Success
//! is a dedicated non-zero code: a `--exact` filter that matches nothing makes
//! libtest exit 0, and that must not read as a pass.
#![cfg(target_os = "macos")]

use mur_agent_runtime::sandbox::SandboxPolicy;
use mur_common::AgentProfile;
use mur_common::agent::SpawnMode;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const CHILD_ENV: &str = "MUR_PR2_PTY_CONSENT_PROBE";
const SCRIPT: &str = "/usr/bin/script";
/// Text of `Consent::Impossible` in `cmd/agent/perm/pty.rs`.
const NO_TERMINAL: &str = "no terminal to ask";

const EXIT_OK: i32 = 60;
const EXIT_SEAL_FAILED: i32 = 61;
const EXIT_NOT_ENFORCING: i32 = 62;
const EXIT_SCRIPT_FAILED: i32 = 63;
const EXIT_NOT_REFUSED: i32 = 64;

/// Start of the consent prompt in `cmd/consent.rs`.
const PROMPT: &str = "Type 'yes'";
/// Upper bound for one `script` run; a hang fails instead of stalling CI.
const RUN_DEADLINE: Duration = Duration::from_secs(60);

/// Runs `mur agent perm allow-pty <name>` on a fresh PTY via `script` and
/// types `yes` once the prompt is on screen. Returns the transcript.
///
/// `yes` is written only after the prompt shows, and stdin stays open until
/// `script` exits: on EOF `script` writes VEOF to the PTY, and on the macOS
/// CI runners that `^D` reached the line discipline ahead of an early `yes`,
/// so the prompt read an empty line and cancelled.
fn allow_pty_in_script(mur_home: &Path, name: &str) -> std::io::Result<String> {
    let mut child = Command::new(SCRIPT)
        .args(["-q", "/dev/null", env!("CARGO_BIN_EXE_mur")])
        .args(["agent", "perm", "allow-pty", name])
        .env("MUR_HOME", mur_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let pumps: Vec<_> = [
        Box::new(child.stdout.take().expect("piped stdout")) as Box<dyn Read + Send>,
        Box::new(child.stderr.take().expect("piped stderr")),
    ]
    .into_iter()
    .map(|mut r| {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = r.read(&mut buf) {
                if tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        })
    })
    .collect();
    drop(tx);

    let deadline = Instant::now() + RUN_DEADLINE;
    let mut transcript = Vec::new();
    let mut typed = false;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(chunk) => transcript.extend_from_slice(&chunk),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = child.kill();
                break;
            }
        }
        if !typed && String::from_utf8_lossy(&transcript).contains(PROMPT) {
            stdin.write_all(b"yes\n")?;
            typed = true;
        }
    }
    child.wait()?;
    drop(stdin);
    for p in pumps {
        let _ = p.join();
    }
    Ok(String::from_utf8_lossy(&transcript).into_owned())
}

fn child(mur_home: &Path, name: &str) -> ! {
    use mur_agent_runtime::sandbox::macos::apply_macos;

    // `Any` keeps the probe on consent: under an exec allowlist the seal
    // would refuse the test-built `mur` before it could ask anything (#2317).
    let policy = SandboxPolicy {
        pty: true,
        spawn_mode: SpawnMode::Any,
        fs_write: vec![mur_home.to_path_buf()],
        ..SandboxPolicy::default()
    };
    match apply_macos(&policy) {
        Err(e) => {
            eprintln!("probe: seal failed: {e:#}");
            std::process::exit(EXIT_SEAL_FAILED);
        }
        Ok(s) if !s.enforcing => std::process::exit(EXIT_NOT_ENFORCING),
        Ok(_) => {}
    }
    let transcript = match allow_pty_in_script(mur_home, name) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("probe: script failed: {e}");
            std::process::exit(EXIT_SCRIPT_FAILED);
        }
    };
    eprintln!("probe transcript:\n{transcript}");
    if !transcript.contains(NO_TERMINAL) {
        std::process::exit(EXIT_NOT_REFUSED);
    }
    std::process::exit(EXIT_OK);
}

fn mur_create(mur_home: &Path, bin_dir: &Path, name: &str) {
    let out = Command::new(env!("CARGO_BIN_EXE_mur"))
        .env("MUR_HOME", mur_home)
        .env("MUR_AGENT_BIN_DIR", bin_dir)
        .env("MUR_AGENT_RUNTIME_BIN", "/tmp/runtime-stub")
        .args(["agent", "create", name, "--no-interactive"])
        .output()
        .expect("spawn mur create");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn pty_granted(mur_home: &Path, name: &str) -> bool {
    let path: PathBuf = mur_home.join("agents").join(name).join("profile.yaml");
    let yaml = std::fs::read_to_string(path).unwrap();
    let profile: AgentProfile = serde_yaml_ng::from_str(&yaml).unwrap();
    profile.entitlements.processes.pty
}

#[test]
fn consent_prompt_inside_script_refuses_when_sealed() {
    if let Some(spec) = std::env::var_os(CHILD_ENV) {
        let spec = spec.to_string_lossy().into_owned();
        let (home, name) = spec.split_once('\n').expect("probe spec");
        child(Path::new(home), name);
    }
    // A nested seal is refused (macOS, #1697), and a sealed parent would make
    // the unsealed control meaningless. This is the only skip.
    if mur_common::presence::process_sealed() {
        eprintln!("skip: test process is already sealed");
        return;
    }
    let mur_home = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    let home = mur_home.path().canonicalize().unwrap();
    mur_create(&home, bin_dir.path(), "control");
    mur_create(&home, bin_dir.path(), "sealed");

    // Control: unsealed, the typed `yes` reaches the prompt through the PTY.
    let transcript = allow_pty_in_script(&home, "control").unwrap();
    assert!(
        pty_granted(&home, "control"),
        "control failed: unsealed `yes` through script did not grant\n{transcript}"
    );

    let name = concat!(
        module_path!(),
        "::consent_prompt_inside_script_refuses_when_sealed"
    );
    let name = name.split_once("::").map_or(name, |(_, rest)| rest);
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, format!("{}\nsealed", home.display()))
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    let why = match out.status.code() {
        Some(EXIT_OK) => None,
        Some(EXIT_SEAL_FAILED) => Some("sandbox setup failed"),
        Some(EXIT_NOT_ENFORCING) => Some("seal reported not enforcing"),
        Some(EXIT_SCRIPT_FAILED) => Some("could not run script(1)"),
        Some(EXIT_NOT_REFUSED) => Some("consent did not refuse inside the sandbox"),
        Some(0) => Some("child ran no test: the --exact filter matched nothing"),
        _ => Some("unexpected child exit"),
    };
    if let Some(why) = why {
        panic!("{why} (exit {:?})\n{err}", out.status.code());
    }
    assert!(
        !pty_granted(&home, "sealed"),
        "sealed agent granted itself a PTY\n{err}"
    );
}
