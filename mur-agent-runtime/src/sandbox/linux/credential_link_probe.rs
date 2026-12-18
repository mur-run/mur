//! Kernel probe: can a sandboxed agent give a protected file a second name?
//!
//! `policy::exec_files` grants an ELF interpreter by path and does no inode
//! scan of the read-protected roots (#2915 round 4). That is sound only on
//! the premise that an agent cannot `link` or `rename` a file out of a
//! directory it holds no right on into one it may write: Landlock (ABI ≥ 2,
//! `Refer`) refuses a reparenting that would give the file more access at
//! its new name. Plain Unix DAC would allow the `link` — the agent's uid
//! owns the key — so a pass here is Landlock's doing. If this test ever
//! fails, the premise is gone and the interpreter grant needs an identity
//! check again; do not loosen the test.
//!
//! Controls: before sealing, the child links and renames sibling files out
//! of the protected dir into the work dir, so DAC and the filesystem do
//! allow both operations and a refusal afterwards is Landlock's. A refusal
//! counts only as `EXDEV` or `EACCES` (Landlock's two answers for a denied
//! reparenting); any other error fails the test instead of passing it.
//!
//! On a Linux kernel without Landlock enforcing, this test FAILS rather than
//! skips: the premise it pins is a security property, and an unproven one
//! must not read as green. Run it on a kernel with Landlock (ABI ≥ 2).
//!
//! `restrict_self` is irreversible, so the sandboxed half runs in a child
//! re-exec of this test binary, selected by an env var.

use super::apply_linux;
use crate::sandbox::SandboxPolicy;
use std::path::Path;
use std::process::Command;

const CHILD_ENV: &str = "MUR_LANDLOCK_LINK_PROBE_DIR";

const EXIT_ALL_REFUSED: i32 = 10;
const EXIT_LINK_OK: i32 = 11;
const EXIT_RENAME_OK: i32 = 12;
const EXIT_NOT_ENFORCING: i32 = 13;
const EXIT_CONTROL_FAILED: i32 = 14;
const EXIT_SETUP_FAILED: i32 = 15;
const EXIT_UNEXPECTED_ERROR: i32 = 16;

const PROTECTED: &str = "keys";
const WORK: &str = "work";
const KEY: &str = "agent.key";
const LINK_CONTROL: &str = "link-control";
const RENAME_CONTROL: &str = "rename-control";

/// True when `e` is how Landlock refuses a reparenting.
fn landlock_refusal(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EXDEV) | Some(libc::EACCES))
}

/// Exit for a `link`/`rename` attempt after sealing: success and any error
/// other than a Landlock refusal both end the probe.
fn expect_refused(what: &str, r: std::io::Result<()>, ok_code: i32) {
    match r {
        Ok(()) => {
            eprintln!("probe: {what} out of the protected dir SUCCEEDED");
            std::process::exit(ok_code);
        }
        Err(e) if landlock_refusal(&e) => {}
        Err(e) => {
            eprintln!("probe: {what} failed, but not as a Landlock refusal: {e}");
            std::process::exit(EXIT_UNEXPECTED_ERROR);
        }
    }
}

fn child(root: &Path) -> ! {
    let keys = root.join(PROTECTED);
    let work = root.join(WORK);
    // Positive controls, unsandboxed: the same two operations on siblings of
    // the key succeed, so a refusal after sealing is not DAC or the fs.
    if let Err(e) = std::fs::hard_link(keys.join(LINK_CONTROL), work.join("pre-linked")) {
        eprintln!("probe: unsandboxed link control failed: {e}");
        std::process::exit(EXIT_CONTROL_FAILED);
    }
    if let Err(e) = std::fs::rename(keys.join(RENAME_CONTROL), work.join("pre-moved")) {
        eprintln!("probe: unsandboxed rename control failed: {e}");
        std::process::exit(EXIT_CONTROL_FAILED);
    }
    // The agent's shape: a writable work dir, nothing at all on the keys dir.
    let policy = SandboxPolicy {
        fs_write: vec![work.clone()],
        ..SandboxPolicy::default()
    };
    let status = match apply_linux(&policy) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("probe: apply_linux failed: {e:#}");
            std::process::exit(EXIT_SETUP_FAILED);
        }
    };
    if !status.enforcing {
        eprintln!("probe: Landlock not enforcing on this kernel");
        std::process::exit(EXIT_NOT_ENFORCING);
    }
    // Control: links inside the writable dir work, or a refusal below would
    // prove nothing about reparenting.
    let own = work.join("own");
    if std::fs::write(&own, "x").is_err() || std::fs::hard_link(&own, work.join("own2")).is_err() {
        eprintln!("probe: control link inside the writable dir failed");
        std::process::exit(EXIT_CONTROL_FAILED);
    }
    expect_refused(
        "link()",
        std::fs::hard_link(keys.join(KEY), work.join("linked")),
        EXIT_LINK_OK,
    );
    expect_refused(
        "rename()",
        std::fs::rename(keys.join(KEY), work.join("moved")),
        EXIT_RENAME_OK,
    );
    std::process::exit(EXIT_ALL_REFUSED);
}

#[test]
fn a_sandboxed_agent_cannot_name_a_protected_file_outside_its_root() {
    if let Some(dir) = std::env::var_os(CHILD_ENV) {
        child(Path::new(&dir));
    }

    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join(PROTECTED)).unwrap();
    std::fs::create_dir(tmp.path().join(WORK)).unwrap();
    for f in [KEY, LINK_CONTROL, RENAME_CONTROL] {
        std::fs::write(tmp.path().join(PROTECTED).join(f), "secret").unwrap();
    }

    let name = concat!(
        module_path!(),
        "::a_sandboxed_agent_cannot_name_a_protected_file_outside_its_root"
    );
    let name = name.split_once("::").map_or(name, |(_, rest)| rest);
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, tmp.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let code = out.status.code();
    eprintln!("child exit={code:?}\n{stderr}");

    assert_ne!(
        code,
        Some(EXIT_NOT_ENFORCING),
        "kernel has no Landlock; probe proves nothing"
    );
    assert_ne!(
        code,
        Some(EXIT_CONTROL_FAILED),
        "write-grant control failed"
    );
    assert_ne!(code, Some(EXIT_SETUP_FAILED), "sandbox setup failed");
    assert_ne!(
        code,
        Some(EXIT_UNEXPECTED_ERROR),
        "link/rename failed for a reason other than Landlock"
    );
    assert_eq!(
        code,
        Some(EXIT_ALL_REFUSED),
        "a sandboxed agent named a protected file outside its root; \
         exec_files' path-only interpreter grant is no longer sound"
    );
    assert!(tmp.path().join(PROTECTED).join(KEY).exists());
}
