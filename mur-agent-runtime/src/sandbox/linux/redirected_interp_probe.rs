//! #2931 on a real kernel: a redirectable name must not turn into a read
//! grant. `lit/bin` is an allowlisted literal outside every write grant whose
//! `PT_INTERP` names `work/ld.so`, a symlink in the write grant pointed at
//! `keys/interp-key`; `work/tool` is an allowlisted literal that is itself
//! such a symlink, pointed at `keys/literal-key`. After the seal both keys
//! must read as `EACCES`. Positive control, so the refusal is about the
//! redirect and not a broken file grant: `lit/ok`, whose `PT_INTERP` names
//! the trusted `lit/loader`, still makes that loader readable. Same re-exec
//! shape as `writable_literal_interp_probe`: `restrict_self` is irreversible.

use super::apply_linux;
use crate::sandbox::SandboxPolicy;
use crate::sandbox::policy::test_elf64_with_interp;
use std::path::{Path, PathBuf};
use std::process::Command;

const ENV: &str = "MUR_LANDLOCK_REDIRECTED_INTERP_DIR";

/// Not 0: libtest also exits 0 when `--exact` matched nothing.
const EXIT_OK: i32 = 42;
const EXIT_NOT_ENFORCING: i32 = 20;
const EXIT_SETUP_FAILED: i32 = 21;
const EXIT_INTERP_KEY_READ: i32 = 22;
const EXIT_LITERAL_KEY_READ: i32 = 23;
const EXIT_TRUSTED_INTERP_DENIED: i32 = 24;
const EXIT_UNEXPECTED_ERROR: i32 = 25;

struct Fixture {
    interp_key: PathBuf,
    literal_key: PathBuf,
    redirected_interp_literal: PathBuf,
    redirected_literal: PathBuf,
    trusted_literal: PathBuf,
    trusted_loader: PathBuf,
}

fn fixture(root: &Path) -> Fixture {
    for d in ["keys", "work", "lit"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    let interp_key = root.join("keys/interp-key");
    let literal_key = root.join("keys/literal-key");
    std::fs::write(&interp_key, b"secret").unwrap();
    std::fs::write(&literal_key, b"secret").unwrap();
    let trusted_loader = root.join("lit/loader");
    std::fs::write(&trusted_loader, b"loader").unwrap();
    let link = |at: PathBuf, to: &Path| {
        if at.symlink_metadata().is_err() {
            std::os::unix::fs::symlink(to, &at).unwrap();
        }
        at
    };
    let ld = link(root.join("work/ld.so"), &interp_key);
    let elf = |path: PathBuf, interp: &Path| {
        std::fs::write(&path, test_elf64_with_interp(&interp.to_string_lossy())).unwrap();
        path
    };
    Fixture {
        redirected_interp_literal: elf(root.join("lit/bin"), &ld),
        redirected_literal: link(root.join("work/tool"), &literal_key),
        trusted_literal: elf(root.join("lit/ok"), &trusted_loader),
        interp_key,
        literal_key,
        trusted_loader,
    }
}

/// Only `work/` is writable and nothing is readable: every read below comes
/// from a file exec rule or from nothing.
fn policy(root: &Path, fx: &Fixture) -> SandboxPolicy {
    SandboxPolicy {
        fs_write: vec![root.join("work")],
        spawn_allowed_paths: vec![
            fx.redirected_interp_literal.clone(),
            fx.redirected_literal.clone(),
            fx.trusted_literal.clone(),
        ],
        ..SandboxPolicy::default()
    }
}

/// `EXIT_OK` when `path` reads as `EACCES`, `hit` when it reads at all.
fn refused(path: &Path, hit: i32) -> i32 {
    match std::fs::read(path) {
        Ok(_) => hit,
        Err(e) if e.raw_os_error() == Some(libc::EACCES) => EXIT_OK,
        Err(e) => {
            eprintln!("probe: read {}: {e}", path.display());
            EXIT_UNEXPECTED_ERROR
        }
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
    let code = match refused(&fx.interp_key, EXIT_INTERP_KEY_READ) {
        EXIT_OK => refused(&fx.literal_key, EXIT_LITERAL_KEY_READ),
        other => other,
    };
    std::process::exit(code);
}

#[test]
fn a_redirectable_name_cannot_grant_a_read_of_what_it_points_at() {
    if let Some(dir) = std::env::var_os(ENV) {
        child(Path::new(&dir));
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let fx = fixture(&root);
    // Negative control: unsandboxed, both keys read through their links.
    assert_eq!(std::fs::read(root.join("work/ld.so")).unwrap(), b"secret");
    assert_eq!(std::fs::read(&fx.redirected_literal).unwrap(), b"secret");

    let name = format!(
        "{}::a_redirectable_name_cannot_grant_a_read_of_what_it_points_at",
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
        Some(EXIT_INTERP_KEY_READ) => "a redirectable PT_INTERP granted a read of the key",
        Some(EXIT_LITERAL_KEY_READ) => "a redirectable literal granted a read of the key",
        Some(EXIT_TRUSTED_INTERP_DENIED) => {
            "a trusted literal's interpreter was not readable; probe proves nothing"
        }
        Some(EXIT_UNEXPECTED_ERROR) => "reading a key failed for a reason other than EACCES",
        Some(0) => "child ran no test: the --exact name matched nothing",
        _ => "child exited unexpectedly",
    };
    panic!("{why}");
}
