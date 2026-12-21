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

/// #2912: what `exec_grants()` returns in each mode. The vector has one
/// shape everywhere — `fs_exec`, the allowlist prefixes, then the literals —
/// and Strict differs only by an empty `fs_exec`. `Any` carries the same
/// grants (Landlock still handles `Execute` there) while its reported reach
/// stays unrestricted on both backends.
#[test]
fn exec_grants_by_mode() {
    let base = |mode| SandboxPolicy {
        spawn_mode: mode,
        fs_exec: if mode == SpawnMode::Strict {
            vec![]
        } else {
            vec![p("/usr/bin")]
        },
        spawn_allowed_paths: vec![p("/opt/tool/bin/t")],
        spawn_allowed_prefixes: vec![p("/opt/tool")],
        ..SandboxPolicy::default()
    };
    let full = vec![p("/usr/bin"), p("/opt/tool"), p("/opt/tool/bin/t")];
    for (mode, want) in [
        (SpawnMode::None, full.clone()),
        (SpawnMode::Allowlist, full.clone()),
        (SpawnMode::Any, full),
        (
            SpawnMode::Strict,
            vec![p("/opt/tool"), p("/opt/tool/bin/t")],
        ),
    ] {
        let pol = base(mode);
        assert_eq!(pol.exec_grants(), want, "{mode:?}");
        assert_eq!(
            pol.exec_grant_files(),
            vec![p("/opt/tool/bin/t")],
            "{mode:?}"
        );
        for backend in [ExecBackend::Seatbelt, ExecBackend::Landlock] {
            let unrestricted = pol.exec_reach(backend).unrestricted;
            assert_eq!(unrestricted, mode == SpawnMode::Any, "{mode:?} {backend:?}");
        }
    }
}

/// #2911: Landlock installs `exec_grant_dirs()` as directory rules and
/// `exec_grant_files()` as file rules, so a literal is never in the
/// directory list — not even one whose path now resolves to a directory.
#[cfg(unix)]
#[test]
fn a_literal_is_never_a_directory_exec_rule() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let target = root.join("target");
    std::fs::create_dir_all(&target).unwrap();
    let link = root.join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let pol = SandboxPolicy {
        spawn_allowed_paths: vec![link.clone()],
        ..SandboxPolicy::default()
    };
    assert!(!pol.exec_grant_dirs().contains(&link));
    assert_eq!(pol.exec_grant_files(), vec![link.clone()]);
    let r = pol.exec_reach(ExecBackend::Landlock);
    assert!(!r.dirs.contains(&link), "{r:?}");
    assert!(
        !pol.may_exec(Some(ExecBackend::Landlock), &link.join("inner")),
        "a directory literal must not reach beneath itself"
    );
}

/// #2912: a dynamic literal's ELF interpreter is granted by name in every
/// mode, `Any` included — Landlock still handles `Execute` there, so a
/// custom loader outside the read grants needs this file rule to start.
// `PT_INTERP` is an absolute Unix path: a Windows temp dir never parses as
// one, and there is no ELF loader to grant there. Linux and macOS only:
// elsewhere `opened_path` is unknown, so the literal is still granted
// (its canonical path stands in) but its interpreter is refused.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_literal_brings_its_elf_interpreter_outside_strict_too() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let loader = root.join("custom-ld.so");
    std::fs::write(&loader, b"").unwrap();
    let bin = root.join("tool");
    std::fs::write(
        &bin,
        crate::sandbox::policy::elf_interp::test_elf64_with_interp(&loader.to_string_lossy()),
    )
    .unwrap();
    for mode in [
        SpawnMode::Allowlist,
        SpawnMode::None,
        SpawnMode::Strict,
        SpawnMode::Any,
    ] {
        let pol = SandboxPolicy {
            spawn_mode: mode,
            spawn_allowed_paths: vec![bin.clone()],
            ..SandboxPolicy::default()
        };
        let files = pol.exec_grant_files();
        assert!(files.contains(&loader), "{mode:?}: {files:?}");
        assert!(
            pol.may_exec(Some(ExecBackend::Landlock), &loader),
            "{mode:?}"
        );
    }
}

/// #2921: a literal under a write grant — written or through an alias that
/// resolves there — may not name its interpreter; one outside may.
#[cfg(unix)]
#[test]
fn a_literal_under_a_write_grant_is_not_trusted_for_its_interpreter() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let work = root.join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join("tool"), b"").unwrap();
    std::os::unix::fs::symlink(work.join("tool"), root.join("alias")).unwrap();
    std::fs::write(root.join("sys"), b"").unwrap();
    let pol = SandboxPolicy {
        fs_write: vec![work.clone()],
        ..SandboxPolicy::default()
    };
    assert!(!pol.name_unredirectable(&work.join("tool")));
    assert!(!pol.name_unredirectable(&root.join("alias")));
    assert!(pol.name_unredirectable(&root.join("sys")));
}

/// #2931 review: a literal outside every write grant that reaches a file
/// outside them through a symlink *inside* one is still redirectable — the
/// agent can repoint the middle hop — so neither end being clean trusts it.
/// The same holds for a symlinked directory on the way.
#[cfg(unix)]
#[test]
fn a_literal_through_a_writable_middle_symlink_is_not_trusted() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let work = root.join("work");
    let sys = root.join("sys");
    std::fs::create_dir(&work).unwrap();
    std::fs::create_dir(&sys).unwrap();
    std::fs::write(sys.join("tool"), b"").unwrap();
    std::os::unix::fs::symlink(sys.join("tool"), work.join("hop")).unwrap();
    std::os::unix::fs::symlink(work.join("hop"), root.join("alias")).unwrap();
    std::os::unix::fs::symlink(&sys, work.join("dirhop")).unwrap();
    std::os::unix::fs::symlink(work.join("dirhop"), root.join("diralias")).unwrap();
    let pol = SandboxPolicy {
        fs_write: vec![work.clone()],
        ..SandboxPolicy::default()
    };
    assert!(!pol.name_unredirectable(&root.join("alias")));
    assert!(!pol.name_unredirectable(&root.join("diralias").join("tool")));
    assert!(pol.name_unredirectable(&sys.join("tool")));

    // A `..` in a link target that climbs out through a writable directory:
    // the agent can swap `work/d` for a symlink (or create `work/gone` as
    // one), so where `../..` lands is theirs to choose (#2931 re-review).
    std::fs::create_dir(work.join("d")).unwrap();
    std::os::unix::fs::symlink("work/d/../../sys/tool", root.join("via-dir")).unwrap();
    std::os::unix::fs::symlink("work/gone/../../sys/tool", root.join("via-gone")).unwrap();
    assert!(!pol.name_unredirectable(&root.join("via-dir")));
    assert!(!pol.name_unredirectable(&root.join("via-gone")));
}

/// #2931 re-review, through the real policy rather than a stub judge: a
/// trusted literal whose `PT_INTERP` is `work/ld.so` — a name in a write
/// grant — gets that interpreter only when the file it opens is already
/// readable. Keeps `name_unredirectable` / `exec_readable_roots` and the
/// `redirected` check from drifting apart. Linux and macOS only, as above.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_redirectable_interpreter_is_judged_by_the_real_policy() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let work = root.join("work");
    let sys = root.join("sys");
    std::fs::create_dir(&work).unwrap();
    std::fs::create_dir(&sys).unwrap();
    let secret = root.join("notes.txt");
    std::fs::write(&secret, b"private").unwrap();
    let loader = work.join("ld.so");
    std::os::unix::fs::symlink(&secret, &loader).unwrap();
    let bin = sys.join("tool");
    std::fs::write(
        &bin,
        crate::sandbox::policy::elf_interp::test_elf64_with_interp(&loader.to_string_lossy()),
    )
    .unwrap();
    let pol = |fs_read: Vec<PathBuf>| SandboxPolicy {
        spawn_mode: SpawnMode::Allowlist,
        fs_read,
        fs_write: vec![work.clone()],
        spawn_allowed_paths: vec![bin.clone()],
        ..SandboxPolicy::default()
    };
    assert!(pol(vec![]).name_unredirectable(&bin));
    let refused = pol(vec![]).exec_grant_files();
    assert!(refused.contains(&bin), "{refused:?}");
    assert!(!refused.contains(&loader), "{refused:?}");
    let granted = pol(vec![root.clone()]).exec_grant_files();
    assert!(granted.contains(&loader), "{granted:?}");
}

/// #2965: in Strict, read grants carry no `Execute`, so a redirectable name
/// (a symlink in a write grant) bound to a file that is readable but not
/// executable must not get a rule — the rule carries `Execute`. Outside
/// Strict the read grant already carries `Execute`, so the name adds no
/// reach and stays granted.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn strict_redirected_name_cannot_make_a_readable_file_executable() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let work = root.join("work");
    let data = root.join("data");
    std::fs::create_dir(&work).unwrap();
    std::fs::create_dir(&data).unwrap();
    let target = data.join("payload");
    std::fs::write(&target, b"#!/bin/sh\n").unwrap();
    let link = work.join("tool");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let pol = |mode: SpawnMode| SandboxPolicy {
        spawn_mode: mode,
        fs_read: vec![data.clone()],
        fs_write: vec![work.clone()],
        spawn_allowed_paths: vec![link.clone()],
        ..SandboxPolicy::default()
    };
    assert!(!pol(SpawnMode::Strict).name_unredirectable(&link));
    let strict = pol(SpawnMode::Strict).exec_grant_files();
    assert!(!strict.contains(&link), "{strict:?}");
    let allow = pol(SpawnMode::Allowlist).exec_grant_files();
    assert!(allow.contains(&link), "{allow:?}");
}

/// #2965 counterpart: a regular file in a write grant that the user names
/// itself opens exactly what it spells, so Strict still binds it — the
/// narrowing applies only to a name that opens a different file.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn strict_still_binds_an_allowlisted_literal_in_a_write_grant() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let work = root.join("work");
    std::fs::create_dir(&work).unwrap();
    let lit = work.join("tool");
    std::fs::write(&lit, b"#!/bin/sh\n").unwrap();
    let pol = SandboxPolicy {
        spawn_mode: SpawnMode::Strict,
        fs_write: vec![work.clone()],
        spawn_allowed_paths: vec![lit.clone()],
        ..SandboxPolicy::default()
    };
    let files = pol.exec_grant_files();
    assert!(files.contains(&lit), "{files:?}");
}
