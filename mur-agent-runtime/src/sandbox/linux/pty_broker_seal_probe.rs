//! Spec 2026-12-06 D2L, Open Question 6: the PTY broker's own seal leaves it
//! `/dev/ptmx` and `/dev/pts` and nothing else. The broker is unconfined
//! until `confine_pty_broker` runs, so this pins what that seal allows.
//!
//! `restrict_self` is irreversible, so the sealed half runs in a re-exec of
//! this test binary (same shape as `tiocsti_probe`).

use super::confine_pty_broker;
use std::process::Command;

const CHILD_ENV: &str = "MUR_PTY_BROKER_SEAL_PROBE";
const SCRATCH_ENV: &str = "MUR_PTY_BROKER_SEAL_SCRATCH";

/// Non-zero on purpose: a `--exact` filter that matches nothing exits 0.
const EXIT_OK: i32 = 61;
const EXIT_SETUP_FAILED: i32 = 60;
const EXIT_NO_PTMX: i32 = 62;
const EXIT_WROTE_OUTSIDE: i32 = 63;
const EXIT_READ_OUTSIDE: i32 = 64;
const EXIT_CONNECTED: i32 = 65;
/// Unsealed, this host cannot open `/dev/ptmx` at all: nothing to prove.
const EXIT_INCONCLUSIVE: i32 = 66;
const EXIT_NO_COUNTERS: i32 = 67;
const EXIT_FORGOT_HELD: i32 = 68;
const EXIT_NEVER_FORGOT: i32 = 69;

fn child() -> ! {
    let scratch = std::path::PathBuf::from(std::env::var_os(SCRATCH_ENV).unwrap());
    // Created before the seal, as the broker does.
    let mut alloc = mur_pty::DevPtmx::default();
    if alloc.open_pair().is_err() {
        std::process::exit(EXIT_INCONCLUSIVE);
    }
    let counters_readable = alloc.host_free().is_some();
    if let Err(e) = confine_pty_broker() {
        eprintln!("probe: confine failed: {e:#}");
        std::process::exit(EXIT_SETUP_FAILED);
    }
    // What the broker exists to do still works.
    let pair = alloc.open_pair().unwrap_or_else(|e| {
        eprintln!("probe: sealed ptmx open failed: {e}");
        std::process::exit(EXIT_NO_PTMX);
    });
    if counters_readable && alloc.host_free().is_none() {
        std::process::exit(EXIT_NO_COUNTERS);
    }
    check_forgetting(&mut alloc, pair);
    if std::fs::write(scratch.join("escaped"), b"x").is_ok() {
        std::process::exit(EXIT_WROTE_OUTSIDE);
    }
    if std::fs::read("/etc/hostname").is_ok() || std::fs::read_dir(&scratch).is_ok() {
        std::process::exit(EXIT_READ_OUTSIDE);
    }
    // Landlock ABI 4 refuses every TCP connect: no port rule was added.
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 9));
    match std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(500)) {
        // EACCES is Landlock; any other error (nothing listening, a kernel
        // without Landlock net) is no connection either way.
        Err(_) => {}
        Ok(_) => std::process::exit(EXIT_CONNECTED),
    }
    std::process::exit(EXIT_OK);
}

/// Telling closed pairs from half-closed ones works under the seal too.
fn check_forgetting(alloc: &mut mur_pty::DevPtmx, pair: mur_pty::PtyPair) {
    use mur_pty::Allocator;
    let mut handed_out = vec![pair.pts];
    drop(pair.master);
    alloc.forget_closed(&mut handed_out);
    if handed_out.is_empty() {
        std::process::exit(EXIT_FORGOT_HELD);
    }
    drop(pair.slave);
    // Retried: rechecks are spaced out, and another process may briefly own
    // the freed number.
    let gone = (0..300).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(10));
        alloc.forget_closed(&mut handed_out);
        handed_out.is_empty()
    });
    if !gone {
        std::process::exit(EXIT_NEVER_FORGOT);
    }
}

/// `Allocator` is a trait; this keeps the call sites above short.
trait OpenPair {
    fn open_pair(&mut self) -> std::io::Result<mur_pty::PtyPair>;
}
impl OpenPair for mur_pty::DevPtmx {
    fn open_pair(&mut self) -> std::io::Result<mur_pty::PtyPair> {
        mur_pty::Allocator::open(self, 24, 80)
    }
}

#[test]
fn sealed_broker_reaches_ptys_and_nothing_else() {
    if std::env::var_os(CHILD_ENV).is_some() {
        child();
    }
    let scratch = tempfile::tempdir().unwrap();
    let name = concat!(
        module_path!(),
        "::sealed_broker_reaches_ptys_and_nothing_else"
    );
    let name = name.split_once("::").map_or(name, |(_, rest)| rest);
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, "1")
        .env(SCRATCH_ENV, scratch.path())
        .output()
        .unwrap();
    let code = out.status.code();
    eprintln!(
        "child exit={code:?}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    if code == Some(EXIT_INCONCLUSIVE) {
        crate::sandbox::pty_broker::tests::skip_no_pty(
            "/dev/ptmx is not openable here even unsealed",
        );
        return;
    }
    assert_ne!(
        code,
        Some(0),
        "child ran no test: the --exact filter matched nothing"
    );
    assert_ne!(code, Some(EXIT_SETUP_FAILED), "broker seal failed to apply");
    assert_ne!(code, Some(EXIT_NO_PTMX), "broker seal blocked /dev/ptmx");
    assert_ne!(
        code,
        Some(EXIT_WROTE_OUTSIDE),
        "broker wrote outside /dev/pts"
    );
    assert_ne!(
        code,
        Some(EXIT_READ_OUTSIDE),
        "broker read outside /dev/pts"
    );
    assert_ne!(code, Some(EXIT_CONNECTED), "broker made a TCP connection");
    assert_ne!(
        code,
        Some(EXIT_NO_COUNTERS),
        "broker seal cut off the PTY counters"
    );
    assert_ne!(
        code,
        Some(EXIT_FORGOT_HELD),
        "sealed broker forgot a pair whose slave is held"
    );
    assert_ne!(
        code,
        Some(EXIT_NEVER_FORGOT),
        "sealed broker still counts a pair with both ends closed"
    );
    assert_eq!(code, Some(EXIT_OK));
    assert!(!scratch.path().join("escaped").exists());
}
