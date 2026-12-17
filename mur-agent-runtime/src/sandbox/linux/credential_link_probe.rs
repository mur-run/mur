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

const PROTECTED: &str = "keys";
const WORK: &str = "work";
const KEY: &str = "agent.key";

fn child(root: &Path) -> ! {
    let keys = root.join(PROTECTED);
    let work = root.join(WORK);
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
    if let Ok(()) = std::fs::hard_link(keys.join(KEY), work.join("linked")) {
        eprintln!("probe: link() out of the protected dir SUCCEEDED");
        std::process::exit(EXIT_LINK_OK);
    }
    if let Ok(()) = std::fs::rename(keys.join(KEY), work.join("moved")) {
        eprintln!("probe: rename() out of the protected dir SUCCEEDED");
        std::process::exit(EXIT_RENAME_OK);
    }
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
    std::fs::write(tmp.path().join(PROTECTED).join(KEY), "secret").unwrap();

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
    assert_eq!(
        code,
        Some(EXIT_ALL_REFUSED),
        "a sandboxed agent named a protected file outside its root; \
         exec_files' path-only interpreter grant is no longer sound"
    );
    assert!(tmp.path().join(PROTECTED).join(KEY).exists());
}
