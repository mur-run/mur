//! #2911 on a real kernel: Landlock binds rules to objects (inodes) while
//! Seatbelt matches pathnames, so the allowlist reach that the policy tests
//! prove on paper is checked here at `execve` time.
//!
//! - `allowlist`: an `allowed_dirs`-style prefix runs, a literal runs, the
//!   literal's sibling is refused, and a literal that is (or became) a
//!   symlink to a directory grants nothing beneath it.
//! - `strict`: a literal replaced after the ruleset was built (rename-over,
//!   the shape of a reinstall) is refused until the agent restarts — the
//!   rule still names the old inode. Seatbelt would follow the path and run
//!   the new file; Landlock fails closed instead. Documented in
//!   `docs/cookbook/b1-runtime-enforcement.md`.
//!
//! Every fixture is a `#!/bin/sh` script, not a copied binary: multicall
//! coreutils dispatch on `argv[0]`, and a script makes the refused exec the
//! script's own `Execute` check, nothing else. `restrict_self` is
//! irreversible, so the sandboxed half runs in a re-exec of this test binary
//! (same shape as `strict_exec_probe`).

use super::apply_linux;
use crate::sandbox::SandboxPolicy;
use mur_common::agent::SpawnMode;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const ALLOWLIST_ENV: &str = "MUR_LANDLOCK_LITERAL_EXEC_DIR";
const STRICT_ENV: &str = "MUR_LANDLOCK_LITERAL_SWAP_DIR";

/// The child's success verdict. Not 0: libtest also exits 0 when `--exact`
/// matched no test at all, which would make a renamed probe pass vacuously.
const EXIT_OK: i32 = 42;
const EXIT_NOT_ENFORCING: i32 = 20;
const EXIT_SETUP_FAILED: i32 = 21;
const EXIT_PREFIX_DENIED: i32 = 22;
const EXIT_LITERAL_DENIED: i32 = 23;
const EXIT_SIBLING_RAN: i32 = 24;
const EXIT_DIR_LITERAL_WIDENED: i32 = 25;
const EXIT_SWAP_FAILED: i32 = 26;
const EXIT_REPLACED_RAN: i32 = 27;
const EXIT_UNEXPECTED_ERROR: i32 = 28;

/// System roots the scripts' `/bin/sh` and its loader and libraries live
/// under, plus `/dev/null` (`Command::output` opens it for stdin). Read
/// grants: outside Strict they also carry `Execute`, which is why every
/// fixture sits in a temp dir none of these contain.
const SYSTEM_READ: [&str; 6] = ["/usr", "/bin", "/lib", "/lib64", "/etc", "/dev/null"];

const SCRIPT: &[u8] = b"#!/bin/sh\nexit 0\n";

fn script(path: &Path) -> PathBuf {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, SCRIPT).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.to_path_buf()
}

/// What one `execve` of a fixture did. A refusal is only `Denied` when the
/// spawn itself failed with `EACCES`: a script that started and then failed,
/// or a spawn failing for any other reason, is never read as Landlock.
#[derive(Debug, PartialEq, Eq)]
enum Exec {
    Ran,
    Denied,
    Other(String),
}

fn exec(path: &Path) -> Exec {
    match Command::new(path).output() {
        Ok(o) if o.status.success() => Exec::Ran,
        Ok(o) => Exec::Other(format!("started but exited {:?}", o.status)),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Exec::Denied,
        Err(e) => Exec::Other(format!("spawn failed: {e}")),
    }
}

/// The child's verdict on one fixture: `None` when it did what was expected,
/// else the exit code saying how it did not.
fn expect(path: &Path, want: Exec, wrong: i32) -> Option<i32> {
    match exec(path) {
        got if got == want => None,
        Exec::Other(why) => {
            eprintln!("probe: {}: {why}", path.display());
            Some(EXIT_UNEXPECTED_ERROR)
        }
        _ => Some(wrong),
    }
}

fn system_read() -> Vec<PathBuf> {
    SYSTEM_READ.iter().map(PathBuf::from).collect()
}

struct Allowlist {
    prefix_bin: PathBuf,
    literal: PathBuf,
    sibling: PathBuf,
    dir_literal: PathBuf,
    beneath_dir_literal: PathBuf,
}

fn allowlist_fixture(root: &Path) -> Allowlist {
    let target = root.join("dirlit");
    let fx = Allowlist {
        prefix_bin: script(&root.join("tools/bin/ok")),
        literal: script(&root.join("lit/granted")),
        sibling: script(&root.join("lit/sibling")),
        dir_literal: root.join("lit/link"),
        beneath_dir_literal: script(&target.join("inner")),
    };
    if !fx.dir_literal.exists() {
        std::os::unix::fs::symlink(&target, &fx.dir_literal).unwrap();
    }
    fx
}

fn allowlist_policy(root: &Path, fx: &Allowlist) -> SandboxPolicy {
    SandboxPolicy {
        spawn_mode: SpawnMode::Allowlist,
        fs_read: system_read(),
        spawn_allowed_prefixes: vec![root.join("tools")],
        spawn_allowed_paths: vec![fx.literal.clone(), fx.dir_literal.clone()],
        ..SandboxPolicy::default()
    }
}

/// `/bin/sh`, canonical and as named: Strict read grants carry no `Execute`,
/// so the shell every fixture names must be a literal of its own.
fn shell_literals() -> Vec<PathBuf> {
    let sh = PathBuf::from("/bin/sh");
    let mut v = vec![sh.clone()];
    if let Ok(c) = std::fs::canonicalize(&sh)
        && c != sh
    {
        v.push(c);
    }
    v
}

fn strict_policy(root: &Path, literal: &Path) -> SandboxPolicy {
    let mut literals = shell_literals();
    literals.push(literal.to_path_buf());
    SandboxPolicy {
        spawn_mode: SpawnMode::Strict,
        fs_read: system_read(),
        fs_write: vec![root.join("lit")],
        spawn_allowed_paths: literals,
        ..SandboxPolicy::default()
    }
}

fn enforce(policy: &SandboxPolicy) {
    match apply_linux(policy) {
        Ok(s) if s.enforcing => {}
        Ok(_) => std::process::exit(EXIT_NOT_ENFORCING),
        Err(e) => {
            eprintln!("probe: apply_linux failed: {e:#}");
            std::process::exit(EXIT_SETUP_FAILED);
        }
    }
}

fn allowlist_child(root: &Path) -> ! {
    let fx = allowlist_fixture(root);
    enforce(&allowlist_policy(root, &fx));
    let code = expect(&fx.prefix_bin, Exec::Ran, EXIT_PREFIX_DENIED)
        .or_else(|| expect(&fx.literal, Exec::Ran, EXIT_LITERAL_DENIED))
        .or_else(|| expect(&fx.sibling, Exec::Denied, EXIT_SIBLING_RAN))
        .or_else(|| {
            expect(
                &fx.beneath_dir_literal,
                Exec::Denied,
                EXIT_DIR_LITERAL_WIDENED,
            )
        });
    std::process::exit(code.unwrap_or(EXIT_OK));
}

fn strict_child(root: &Path) -> ! {
    let literal = root.join("lit/replaced");
    enforce(&strict_policy(root, &literal));
    if let Some(code) = expect(&literal, Exec::Ran, EXIT_LITERAL_DENIED) {
        std::process::exit(code);
    }
    // Rename-over, as a package manager reinstalls: same path, new inode.
    let fresh = root.join("lit/fresh");
    let swapped = std::fs::write(&fresh, SCRIPT)
        .and_then(|()| std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(0o755)))
        .and_then(|()| std::fs::rename(&fresh, &literal));
    if let Err(e) = swapped {
        eprintln!("probe: swap failed: {e}");
        std::process::exit(EXIT_SWAP_FAILED);
    }
    let code = expect(&literal, Exec::Denied, EXIT_REPLACED_RAN);
    std::process::exit(code.unwrap_or(EXIT_OK));
}

/// Re-exec `test` in a child with `env` pointing at `root`; panic on any
/// verdict but `EXIT_OK` — including a plain 0, which means the child's
/// `--exact` filter ran nothing.
fn run_child(test: &str, env: &str, root: &Path) {
    let name = format!("{}::{test}", module_path!());
    let name = name.split_once("::").map_or(name.as_str(), |(_, r)| r);
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(env, root)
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
        Some(EXIT_PREFIX_DENIED) => "allowlisted prefix was refused",
        Some(EXIT_LITERAL_DENIED) => "allowlisted literal was refused",
        Some(EXIT_SIBLING_RAN) => "the literal's sibling ran",
        Some(EXIT_DIR_LITERAL_WIDENED) => "a directory literal granted everything beneath it",
        Some(EXIT_SWAP_FAILED) => "could not replace the literal inside the sandbox",
        Some(EXIT_REPLACED_RAN) => "a replaced literal kept its exec grant",
        Some(EXIT_UNEXPECTED_ERROR) => "a fixture failed for a reason other than EACCES",
        Some(0) => "child ran no test: the --exact name matched nothing",
        _ => "child exited unexpectedly",
    };
    panic!("{why}");
}

/// A temp root no system read grant contains: those carry `Execute` outside
/// Strict and would make every verdict below vacuous.
fn fixture_root() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    assert!(
        !system_read().iter().any(|g| root.starts_with(g)),
        "fixture {root:?} sits under a system read grant"
    );
    (tmp, root)
}

#[test]
fn allowlist_literals_are_file_rules_at_exec_time() {
    if let Some(dir) = std::env::var_os(ALLOWLIST_ENV) {
        allowlist_child(Path::new(&dir));
    }
    let (_tmp, root) = fixture_root();
    let fx = allowlist_fixture(&root);
    // Negative control: every refused script runs unsandboxed.
    assert_eq!(exec(&fx.sibling), Exec::Ran);
    assert_eq!(exec(&fx.beneath_dir_literal), Exec::Ran);
    run_child(
        "allowlist_literals_are_file_rules_at_exec_time",
        ALLOWLIST_ENV,
        &root,
    );
}

#[test]
fn a_literal_replaced_after_the_seal_is_refused() {
    if let Some(dir) = std::env::var_os(STRICT_ENV) {
        strict_child(Path::new(&dir));
    }
    let (_tmp, root) = fixture_root();
    let literal = script(&root.join("lit/replaced"));
    assert_eq!(exec(&literal), Exec::Ran);
    run_child(
        "a_literal_replaced_after_the_seal_is_refused",
        STRICT_ENV,
        &root,
    );
}
