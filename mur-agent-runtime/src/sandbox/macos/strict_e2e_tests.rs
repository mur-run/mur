//! #2343: `strict` built end to end through `SandboxPolicy::from_entitlements`,
//! not a hand-built policy with an empty `fs_exec`.
use super::*;
use mur_common::agent::{Entitlements, SpawnMode};
use std::path::{Path, PathBuf};

fn policy_for(mode: SpawnMode, allowed: &[&str]) -> SandboxPolicy {
    let mut ent: Entitlements = serde_yaml_ng::from_str(
        "network: {inbound: {ports: []}, outbound: {mode: restricted, allow_hosts: [], allow_ports: [], protocols: [tcp]}}\n\
         filesystem: {read: [], write: [], deny: []}\n\
         processes: {spawn: {mode: strict, allowed: [], allowed_dirs: []}}\n",
    )
    .expect("entitlements yaml");
    ent.processes.spawn.mode = mode;
    ent.processes.spawn.allowed = allowed.iter().map(|s| s.to_string()).collect();
    SandboxPolicy::from_entitlements(&ent, &PathBuf::from("/tmp/agent_home_2343"))
}

#[test]
fn strict_with_empty_allowlist_fences_system_binaries() {
    let policy = strict_policy(&[]);
    assert!(
        exec_permitted(&policy, Path::new("/bin/bash")),
        "shell must stay runnable"
    );
    let leaked: Vec<&str> = [
        "/usr/bin/git",
        "/usr/bin/curl",
        "/usr/bin/ssh",
        "/bin/ls",
        "/usr/bin/env",
    ]
    .into_iter()
    .filter(|p| exec_permitted(&policy, Path::new(p)))
    .collect();
    assert!(
        leaked.is_empty(),
        "strict leaked system binaries: {leaked:?}"
    );
}

#[test]
fn strict_allowing_ssh_opens_ssh_but_not_its_directory() {
    let policy = strict_policy(&["ssh"]);
    assert!(exec_permitted(&policy, Path::new("/usr/bin/ssh")));
    let leaked: Vec<&str> = ["/usr/bin/git", "/usr/bin/scp", "/bin/ls"]
        .into_iter()
        .filter(|p| exec_permitted(&policy, Path::new(p)))
        .collect();
    assert!(leaked.is_empty(), "allowing ssh widened to: {leaked:?}");
}

#[test]
fn strict_fs_exec_holds_no_system_dir() {
    let policy = strict_policy(&[]);
    assert!(
        policy.fs_exec.is_empty(),
        "strict must not grant whole exec dirs: {:?}",
        policy.fs_exec
    );
}

/// Landlock has no `path-literal`: it installs `exec_grants()` as `Execute`
/// rules. Under strict that list must be the literals and prefixes, never a
/// system exec directory (#2343).
#[test]
fn strict_exec_grants_for_landlock_are_literals_only() {
    let policy = strict_policy(&["ssh"]);
    let grants = policy.exec_grants();
    assert!(grants.iter().any(|p| p.ends_with("bash")), "{grants:?}");
    assert!(grants.iter().any(|p| p.ends_with("ssh")), "{grants:?}");
    for dir in ["/bin", "/usr/bin", "/usr/local/bin"] {
        assert!(
            !grants.contains(&PathBuf::from(dir)),
            "strict Landlock exec grants include {dir}: {grants:?}"
        );
    }
}

fn strict_policy(allowed: &[&str]) -> SandboxPolicy {
    policy_for(SpawnMode::Strict, allowed)
}

/// Out of scope for #2343: the other fenced modes keep the system exec dirs.
#[test]
fn allowlist_mode_keeps_system_exec_dirs() {
    let policy = policy_for(SpawnMode::Allowlist, &[]);
    assert!(policy.fs_exec.contains(&PathBuf::from("/usr/bin")));
    assert!(exec_permitted(&policy, Path::new("/usr/bin/git")));
    let grants = policy.exec_grants();
    assert!(
        policy.fs_exec.iter().all(|d| grants.contains(d)),
        "{grants:?}"
    );
}

/// #2904: outside Strict, Landlock must reach exactly what `exec_permitted`
/// (the SBPL `process-exec*` mirror) does for the allowlist entries — a bare
/// `allowed_dirs` prefix and a literal file are executable, a sibling of the
/// literal is not, on both backends.
#[test]
fn allowlist_landlock_exec_grants_match_seatbelt_reach() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let prefix = root.join("tools");
    let lit_dir = root.join("lit");
    std::fs::create_dir_all(&prefix).unwrap();
    std::fs::create_dir_all(&lit_dir).unwrap();
    let literal = lit_dir.join("granted");
    let sibling = lit_dir.join("sibling");
    for f in [&literal, &sibling] {
        std::fs::write(f, b"#!/bin/sh\n").unwrap();
    }
    let mut policy = policy_for(SpawnMode::Allowlist, &[]);
    policy.spawn_allowed_prefixes.push(prefix.clone());
    policy.spawn_allowed_paths.push(literal.clone());
    let grants = policy.exec_grants();
    let landlock = |p: &Path| grants.iter().any(|g| p.starts_with(g));
    for (path, want) in [
        (prefix.join("bin"), true),
        (literal.clone(), true),
        (sibling.clone(), false),
    ] {
        assert_eq!(exec_permitted(&policy, &path), want, "seatbelt {path:?}");
        assert_eq!(landlock(&path), want, "landlock {path:?}: {grants:?}");
    }
}

/// PR #2347 review: Landlock rights are additive, so under strict the read
/// and write rule sources must not carry `Execute` — `exec_grants()` is the
/// only exec source. Other modes keep the old masks.
#[test]
fn only_strict_strips_execute_from_landlock_read_and_write_rules() {
    assert!(!strict_policy(&[]).landlock_read_write_exec());
    for mode in [SpawnMode::Allowlist, SpawnMode::Any, SpawnMode::None] {
        assert!(policy_for(mode, &[]).landlock_read_write_exec(), "{mode:?}");
    }
}
