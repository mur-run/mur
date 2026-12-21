//! #2921 on a real kernel: an allowlisted literal the agent can rewrite must
//! not turn its `PT_INTERP` into a read grant. Before the fix, an agent that
//! could write an allowlisted literal pointed its interpreter at any file the
//! uid can open (a key outside the protected credential paths), and the next
//! seal installed an `Execute | ReadFile` rule on it.
//!
//! The fixture: `keys/key` sits under no grant; `work/bin` is an allowlisted
//! literal inside the write grant whose `PT_INTERP` names that key;
//! `lit/bin` is an allowlisted literal outside every write grant whose
//! `PT_INTERP` names `lit/loader`. After the seal the key must read as
//! `EACCES`, and — positive control, so the refusal is about trust and not a
//! broken interpreter grant — `lit/loader` must read. Same re-exec shape as
//! `credential_link_probe`: `restrict_self` is irreversible.

use super::apply_linux;
use crate::sandbox::SandboxPolicy;
use crate::sandbox::policy::test_elf64_with_interp;
use std::path::{Path, PathBuf};
use std::process::Command;

const ENV: &str = "MUR_LANDLOCK_WRITABLE_LITERAL_DIR";

/// Not 0: libtest also exits 0 when `--exact` matched nothing.
const EXIT_OK: i32 = 42;
const EXIT_NOT_ENFORCING: i32 = 20;
const EXIT_SETUP_FAILED: i32 = 21;
const EXIT_KEY_READ: i32 = 22;
const EXIT_TRUSTED_INTERP_DENIED: i32 = 23;
const EXIT_UNEXPECTED_ERROR: i32 = 24;

struct Fixture {
    key: PathBuf,
    writable_literal: PathBuf,
    trusted_literal: PathBuf,
    trusted_loader: PathBuf,
}

fn fixture(root: &Path) -> Fixture {
    for d in ["keys", "work", "lit"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    let key = root.join("keys/key");
    std::fs::write(&key, b"secret").unwrap();
    let trusted_loader = root.join("lit/loader");
    std::fs::write(&trusted_loader, b"loader").unwrap();
    let elf = |path: PathBuf, interp: &Path| {
        std::fs::write(&path, test_elf64_with_interp(&interp.to_string_lossy())).unwrap();
        path
    };
    Fixture {
        writable_literal: elf(root.join("work/bin"), &key),
        trusted_literal: elf(root.join("lit/bin"), &trusted_loader),
        key,
        trusted_loader,
    }
}

/// Only `work/` is writable and nothing is readable: every read below comes
/// from a file exec rule or from nothing.
fn policy(root: &Path, fx: &Fixture) -> SandboxPolicy {
    SandboxPolicy {
        fs_write: vec![root.join("work")],
        spawn_allowed_paths: vec![fx.writable_literal.clone(), fx.trusted_literal.clone()],
        ..SandboxPolicy::default()
    }
}

fn child(root: &Path) -> ! {
    let fx = fixture(root);
    match apply_linux(&policy(root, &fx)) {
        Ok(s) if s.enforcing => {}
        Ok(_) => std::process::exit(EXIT_NOT_ENFORCING),
        Err(e) => {
            eprintln!("probe: apply_linux failed: {e:#}");
            std::process::exit(EXIT_SETUP_FAILED);
        }
    }
    if let Err(e) = std::fs::read(&fx.trusted_loader) {
        eprintln!("probe: read trusted loader: {e}");
        std::process::exit(EXIT_TRUSTED_INTERP_DENIED);
    }
    let code = match std::fs::read(&fx.key) {
        Ok(_) => EXIT_KEY_READ,
        Err(e) if e.raw_os_error() == Some(libc::EACCES) => EXIT_OK,
        Err(e) => {
            eprintln!("probe: read key: {e}");
            EXIT_UNEXPECTED_ERROR
        }
    };
    std::process::exit(code);
}

#[test]
fn a_writable_literal_cannot_grant_a_read_of_its_interpreter() {
    if let Some(dir) = std::env::var_os(ENV) {
        child(Path::new(&dir));
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let fx = fixture(&root);
    // Negative control: unsandboxed, the key reads.
    assert_eq!(std::fs::read(&fx.key).unwrap(), b"secret");

    let name = format!(
        "{}::a_writable_literal_cannot_grant_a_read_of_its_interpreter",
        module_path!()
    );
    let name = name.split_once("::").map_or(name.as_str(), |(_, r)| r);
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(ENV, &root)
        .output()
        .unwrap();
    let code = out.status.code();
    eprintln!(
        "child exit={code:?}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let why = match code {
        Some(EXIT_OK) => return,
        Some(EXIT_NOT_ENFORCING) => "kernel has no Landlock; probe proves nothing",
        Some(EXIT_SETUP_FAILED) => "sandbox setup failed",
        Some(EXIT_KEY_READ) => "a writable literal's PT_INTERP granted a read of the key",
        Some(EXIT_TRUSTED_INTERP_DENIED) => {
            "a trusted literal's interpreter was not readable; probe proves nothing"
        }
        Some(EXIT_UNEXPECTED_ERROR) => "reading the key failed for a reason other than EACCES",
        Some(0) => "child ran no test: the --exact name matched nothing",
        _ => "child exited unexpectedly",
    };
    panic!("{why}");
}
