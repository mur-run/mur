//! Spec 2026-12-06 D4 (macOS): an agent cannot open the user's terminals.

use super::*;
use std::path::Path;
use std::process::Command;

fn default_profile() -> String {
    build_sbpl_profile(&SandboxPolicy::default())
}

#[test]
fn tty_read_deny_is_emitted_for_every_agent() {
    let profile = default_profile();
    let rule = format!("(deny file-read* (regex #\"{USER_TTY_REGEX}\"))");
    assert!(profile.contains(&rule), "missing D4 deny in:\n{profile}");
}

/// SBPL is last-match-wins: no read allow may follow the deny, or it would
/// reopen the user's ttys.
#[test]
fn tty_read_deny_follows_every_read_allow() {
    let policy = SandboxPolicy {
        fs_read: vec![PathBuf::from("/dev"), PathBuf::from("/")],
        ..SandboxPolicy::default()
    };
    let profile = build_sbpl_profile(&policy);
    let lines: Vec<&str> = profile.lines().collect();
    let deny = lines
        .iter()
        .position(|l| l.contains(USER_TTY_REGEX))
        .expect("D4 deny present");
    let late_allow: Vec<&&str> = lines[deny..]
        .iter()
        .filter(|l| l.contains("(allow file-read"))
        .collect();
    assert!(
        late_allow.is_empty(),
        "read allow after D4 deny: {late_allow:?}"
    );
}

#[test]
fn regex_matches_user_ttys_only() {
    let re = regex::Regex::new(USER_TTY_REGEX).unwrap();
    for p in ["/dev/ttys000", "/dev/ttys1", "/dev/ttys042"] {
        assert!(re.is_match(p), "{p} must be denied");
    }
    for p in [
        "/dev/tty",
        "/dev/null",
        "/dev/ttysx",
        "/dev/ttys000/x",
        "/dev/ptmx",
    ] {
        assert!(!re.is_match(p), "{p} must not be caught");
    }
}

// --- Sealed end to end: re-exec this test binary, seal, try the open. ---

const CHILD_ENV: &str = "MUR_D4_TTY_PROBE";
const EXIT_OPEN_DENIED: i32 = 0;
const EXIT_SEAL_FAILED: i32 = 30;
const EXIT_OPEN_SUCCEEDED: i32 = 31;
const EXIT_STDIO_BROKEN: i32 = 32;

fn child(tty: &Path) -> ! {
    if let Err(e) = init_profile(&default_profile()) {
        eprintln!("probe: seal failed: {e}");
        std::process::exit(EXIT_SEAL_FAILED);
    }
    // The agent's own inherited stdio must keep working after the deny.
    use std::io::Write;
    if writeln!(std::io::stderr(), "probe: sealed").is_err() {
        std::process::exit(EXIT_STDIO_BROKEN);
    }
    match std::fs::File::open(tty) {
        Ok(_) => std::process::exit(EXIT_OPEN_SUCCEEDED),
        Err(e) => {
            eprintln!("probe: open {} refused: {e}", tty.display());
            std::process::exit(EXIT_OPEN_DENIED);
        }
    }
}

/// A tty to aim at: one that exists and that this unsealed process can read,
/// so a refusal inside the child can only come from the profile.
fn readable_user_tty() -> Option<PathBuf> {
    let re = regex::Regex::new(USER_TTY_REGEX).unwrap();
    std::fs::read_dir("/dev")
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| re.is_match(&p.to_string_lossy()))
        .find(|p| std::fs::File::open(p).is_ok())
}

#[test]
fn sealed_agent_cannot_read_a_user_tty() {
    if let Some(tty) = std::env::var_os(CHILD_ENV) {
        child(Path::new(&tty));
    }
    if current_process_sealed() {
        eprintln!("skip: already sealed; macOS refuses a nested sandbox_init (#1697)");
        return;
    }
    let Some(tty) = readable_user_tty() else {
        eprintln!("skip: no readable /dev/ttysN here (headless runner)");
        return;
    };
    let name = concat!(module_path!(), "::sealed_agent_cannot_read_a_user_tty");
    let name = name.split_once("::").map_or(name, |(_, rest)| rest);
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, &tty)
        .output()
        .unwrap();
    let code = out.status.code();
    eprintln!(
        "child exit={code:?}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_ne!(code, Some(EXIT_SEAL_FAILED), "sandbox_init failed");
    assert_ne!(code, Some(EXIT_STDIO_BROKEN), "D4 broke inherited stdio");
    assert_eq!(
        code,
        Some(EXIT_OPEN_DENIED),
        "sealed agent opened {} for reading",
        tty.display()
    );
}
