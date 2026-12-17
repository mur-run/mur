use super::*;

fn p(s: &str) -> PathBuf {
    PathBuf::from(s)
}

fn strict_with_ssh() -> SandboxPolicy {
    SandboxPolicy {
        spawn_mode: SpawnMode::Strict,
        fs_read: vec![p("/usr")],
        fs_write: vec![p("/work")],
        spawn_allowed_paths: vec![p("/bin/bash"), p("/usr/bin/ssh")],
        spawn_allowed_prefixes: vec![p("/opt/tool")],
        ..SandboxPolicy::default()
    }
}

#[test]
fn strict_on_seatbelt_is_the_literals_and_prefixes_only() {
    let r = strict_with_ssh().exec_reach(ExecBackend::Seatbelt);
    assert_eq!(
        r.dirs,
        vec![p("/opt/tool")],
        "no system exec dirs under Strict"
    );
    assert_eq!(r.files, vec![p("/bin/bash"), p("/usr/bin/ssh")]);
    assert!(!r.rw_exec && !r.unrestricted);
}

#[test]
fn strict_on_landlock_gives_read_write_no_exec() {
    let r = strict_with_ssh().exec_reach(ExecBackend::Landlock);
    assert!(
        !r.rw_exec,
        "#2343: Strict read/write grants carry no Execute"
    );
    assert!(!r.dirs.contains(&p("/work")) && !r.dirs.contains(&p("/usr")));
    assert!(r.dirs.contains(&p("/opt/tool")));
    assert!(r.files.contains(&p("/usr/bin/ssh")));
}

#[test]
fn allowlist_differs_from_strict_on_both_backends() {
    let mut pol = strict_with_ssh();
    pol.spawn_mode = SpawnMode::Allowlist;
    let mac = pol.exec_reach(ExecBackend::Seatbelt);
    for d in MACOS_SYSTEM_EXEC_PATHS {
        assert!(mac.dirs.contains(&p(d)), "Allowlist re-allows {d}");
    }
    let lin = pol.exec_reach(ExecBackend::Landlock);
    assert!(lin.rw_exec);
    assert!(
        lin.dirs.contains(&p("/work")),
        "a writable grant is executable"
    );
    // #2904: both backends reach the allowlisted prefix and literal.
    for r in [&mac, &lin] {
        assert!(r.dirs.contains(&p("/opt/tool")), "{r:?}");
        assert!(r.files.contains(&p("/usr/bin/ssh")), "{r:?}");
    }
}

#[test]
fn any_is_unrestricted() {
    let mut pol = strict_with_ssh();
    pol.spawn_mode = SpawnMode::Any;
    assert!(pol.exec_reach(ExecBackend::Landlock).unrestricted);
}

#[test]
fn only_seatbelt_isolates_the_signing_key() {
    assert!(SandboxPolicy::signing_key_isolated(Some(
        ExecBackend::Seatbelt
    )));
    assert!(!SandboxPolicy::signing_key_isolated(Some(
        ExecBackend::Landlock
    )));
    assert!(!SandboxPolicy::signing_key_isolated(None));
}

fn exe(path: &Path) {
    std::fs::write(path, b"#!/bin/sh\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// A bin dir holding `mur` and an unrelated tool, granted as an exec dir:
/// the tool runs, `mur` is refused (#2317) unless allowlisted by literal.
#[test]
fn may_exec_refuses_the_mur_cli_in_an_exec_dir_unless_allowlisted() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = std::fs::canonicalize(tmp.path()).unwrap();
    exe(&bin.join("mur"));
    exe(&bin.join("jq"));
    for backend in [ExecBackend::Seatbelt, ExecBackend::Landlock] {
        let mut pol = SandboxPolicy {
            spawn_mode: SpawnMode::Allowlist,
            fs_exec: vec![bin.clone()],
            ..SandboxPolicy::default()
        };
        assert!(pol.may_exec(Some(backend), &bin.join("jq")), "{backend:?}");
        assert!(
            !pol.may_exec(Some(backend), &bin.join("mur")),
            "{backend:?}"
        );
        pol.spawn_allowed_paths = vec![bin.join("mur")];
        assert!(pol.may_exec(Some(backend), &bin.join("mur")), "{backend:?}");
    }
}

#[test]
fn may_exec_outside_every_grant_is_refused_and_any_or_no_backend_allows() {
    let pol = strict_with_ssh();
    assert!(!pol.may_exec(Some(ExecBackend::Seatbelt), &p("/elsewhere/mur")));
    assert!(pol.may_exec(Some(ExecBackend::Seatbelt), &p("/usr/bin/ssh")));
    assert!(pol.may_exec(None, &p("/elsewhere/mur")));
    let mut any = strict_with_ssh();
    any.spawn_mode = SpawnMode::Any;
    assert!(any.may_exec(Some(ExecBackend::Landlock), &p("/elsewhere/mur")));
}
