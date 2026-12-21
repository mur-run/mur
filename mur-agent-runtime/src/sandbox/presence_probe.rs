//! Spec 2026-12-06 D3, behavioral: a sealed process holding a real PTY on
//! stdin, stdout and stderr is not a person. Every presence helper a consent
//! gate calls must say so.
//!
//! The PTY is opened and installed on fds 0–2 before sealing — the shape an
//! agent gets from `script` or `tmux`. The unsealed run is the control: the
//! same PTY must read as a person there, or the sealed "no" proves nothing.
//! Sealing is irreversible, so each run is a child re-exec of this test
//! binary. The child answers through its exit code, because its stdio is the
//! PTY. Success is a dedicated non-zero code: a `--exact` filter that matches
//! nothing makes libtest exit 0, and that must not read as a pass.

use super::SandboxPolicy;
use std::process::Command;

const CHILD_ENV: &str = "MUR_D3_PRESENCE_PROBE";
const MODE_UNSEALED: &str = "unsealed";
const MODE_SEALED: &str = "sealed";

const EXIT_OK: i32 = 55;
const EXIT_NO_PTY: i32 = 50;
const EXIT_SEAL_FAILED: i32 = 51;
const EXIT_NOT_A_TTY: i32 = 52;
const EXIT_WRONG_ANSWER: i32 = 53;
const EXIT_ALREADY_SEALED: i32 = 54;

fn seal() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        super::linux::apply_linux(&SandboxPolicy::default())
            .map(|_| ())
            .map_err(|e| format!("{e:#}"))
    }
    #[cfg(target_os = "macos")]
    {
        super::macos::init_profile(&super::macos::build_sbpl_profile(&SandboxPolicy::default()))
    }
}

fn child(mode: &str) -> ! {
    use mur_common::presence;
    use std::io::IsTerminal;

    if presence::process_sealed() {
        std::process::exit(EXIT_ALREADY_SEALED);
    }
    let (mut master, mut slave) = (0, 0);
    // SAFETY: openpty writes two fds into the out-params; NULL name, termios
    // and winsize are allowed.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        std::process::exit(EXIT_NO_PTY);
    }
    // `master` stays open until exit so the slave is never hung up.
    for fd in 0..=2 {
        // SAFETY: both fds are open; dup2 has no memory preconditions.
        if unsafe { libc::dup2(slave, fd) } == -1 {
            std::process::exit(EXIT_NO_PTY);
        }
    }
    let all_tty = std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal();
    if !all_tty {
        std::process::exit(EXIT_NOT_A_TTY);
    }
    let expect_person = match mode {
        MODE_SEALED => {
            if seal().is_err() {
                std::process::exit(EXIT_SEAL_FAILED);
            }
            false
        }
        _ => true,
    };
    let answers = [
        presence::human_terminal(),
        presence::human_terminal_stdout(),
        presence::human_stdin(),
        !presence::process_sealed(),
    ];
    if answers.iter().any(|&a| a != expect_person) {
        std::process::exit(EXIT_WRONG_ANSWER);
    }
    std::process::exit(EXIT_OK);
}

fn run(mode: &str) -> Option<i32> {
    let name = concat!(module_path!(), "::", "pty_presence");
    let name = name.split_once("::").map_or(name, |(_, rest)| rest);
    let filter = format!("{name}_{mode}");
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &filter, "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, mode)
        .output()
        .unwrap();
    out.status.code()
}

fn check(mode: &str) {
    if let Some(m) = std::env::var_os(CHILD_ENV) {
        child(&m.to_string_lossy());
    }
    // A nested seal is refused (macOS, #1697) and a sealed parent would make
    // the unsealed control meaningless. This is the only skip.
    if mur_common::presence::process_sealed() {
        eprintln!("skip: test process is already sealed");
        return;
    }
    let code = run(mode);
    let why = match code {
        Some(EXIT_OK) => return,
        Some(EXIT_NO_PTY) => "could not open a pty",
        Some(EXIT_SEAL_FAILED) => "sandbox setup failed",
        Some(EXIT_NOT_A_TTY) => "the pty did not register as a tty on fds 0-2",
        Some(EXIT_WRONG_ANSWER) if mode == MODE_SEALED => {
            "a presence helper reported a person inside the sandbox"
        }
        Some(EXIT_WRONG_ANSWER) => "control failed: an unsealed pty did not read as a person",
        Some(EXIT_ALREADY_SEALED) => "child started sealed",
        Some(0) => "child ran no test: the --exact filter matched nothing",
        _ => "unexpected child exit",
    };
    panic!("{mode}: {why} (exit {code:?})");
}

/// Control: without the sandbox, the PTY reads as a person on every helper.
#[test]
fn pty_presence_unsealed() {
    check(MODE_UNSEALED);
}

/// D3: inside the sandbox, the same PTY reads as nobody on every helper.
#[test]
fn pty_presence_sealed() {
    check(MODE_SEALED);
}
