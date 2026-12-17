//! The captured seal must not learn about worktrees created after it (§3.3).

use super::*;
use crate::sandbox::policy::SandboxPolicy;
use mur_common::agent::{AgentProfile, SpawnMode};

fn git(dir: &Path, args: &[&str]) -> bool {
    std::process::Command::new("git")
        .args(["-c", "user.email=t@t", "-c", "user.name=t"])
        .args(args)
        .current_dir(dir)
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Strict, because only there is `allowed_dirs` an exec rule on both
/// backends: under Allowlist, Landlock execs from `fs_exec` and the read and
/// write grants alone (`SandboxPolicy::exec_grants`), so a bare build-lane
/// grant would test nothing on Linux.
fn policy_granting(dir: &Path, home: &Path) -> SandboxPolicy {
    let mut ent = AgentProfile::default_for_tests().entitlements;
    ent.processes.spawn.mode = SpawnMode::Strict;
    ent.processes.spawn.allowed_dirs = vec![dir.to_string_lossy().into_owned()];
    SandboxPolicy::from_entitlements(&ent, home)
}

#[test]
fn a_worktree_created_after_capture_is_not_executable() {
    let tmp = tempfile::tempdir().unwrap();
    // Not `std::fs::canonicalize`: its `\\?\` form on Windows is a path git
    // refuses for `worktree add`.
    let root = mur_track::turn::canonicalize(tmp.path()).unwrap();
    let main = root.join("main");
    std::fs::create_dir_all(main.join("target")).unwrap();
    if !git(&main, &["init", "-q"]) {
        eprintln!("SKIP: git unavailable");
        return;
    }
    std::fs::write(main.join("f"), "x").unwrap();
    assert!(git(&main, &["add", "f"]) && git(&main, &["commit", "-qm", "i"]));

    let home = root.join("home");
    let sealed = SealedExec::new(
        policy_granting(&main.join("target"), &home),
        ExecBackend::current(),
    );

    // The fleet order: the worktree appears after the seal.
    let wt = root.join("wt");
    assert!(git(
        &main,
        &["worktree", "add", "-q", wt.to_str().unwrap(), "-b", "b"]
    ));
    let late = wt.join("target/debug/build/x/build-script-build");

    if ExecBackend::current().is_some() {
        assert!(
            !sealed.may_exec(&late),
            "the captured seal never covered a post-seal worktree"
        );
    }
    assert!(
        sealed.may_exec(&main.join("target/turns/wt/debug/build-script-build")),
        "the main checkout's target was granted at seal"
    );
    // The trap the capture avoids: a rebuild expands into the new worktree.
    let rebuilt = policy_granting(&main.join("target"), &home);
    if let Some(backend) = ExecBackend::current() {
        assert!(rebuilt.may_exec(
            Some(backend),
            &mur_track::turn::canonicalize(&wt).unwrap().join("target/x")
        ));
    }
}

#[test]
fn canonical_prefix_keeps_the_missing_tail() {
    let tmp = tempfile::tempdir().unwrap();
    let canon = std::fs::canonicalize(tmp.path()).unwrap();
    assert_eq!(
        canonical_prefix(&tmp.path().join("a/b")),
        canon.join("a").join("b")
    );
}
