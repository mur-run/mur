use super::*;
use crate::sandbox::policy::elf_interp::test_elf64_with_interp;

fn root() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    (tmp, root)
}

/// A dynamic "binary" at `root/name` whose `PT_INTERP` names `root/<loader>`.
fn elf_with_loader(root: &Path, name: &str, loader: &str) -> (PathBuf, PathBuf) {
    let loader = root.join(loader);
    std::fs::write(&loader, b"").unwrap();
    let bin = root.join(name);
    std::fs::write(&bin, test_elf64_with_interp(&loader.to_string_lossy())).unwrap();
    (bin, loader)
}

fn any(_: &Path) -> bool {
    true
}

fn paths(files: &[ExecFile]) -> Vec<PathBuf> {
    files.iter().map(|f| f.path.clone()).collect()
}

/// Linux and macOS only: elsewhere `opened_path` is unknown and refuses.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_regular_literal_is_opened_with_its_interpreter() {
    let (_t, root) = root();
    let (bin, loader) = elf_with_loader(&root, "tool", "ld.so");
    let got = paths(&open_exec_files(std::slice::from_ref(&bin), &[], any, &[]));
    assert_eq!(got, vec![bin, loader]);
}

/// Review #2915 (1): a literal that is not a regular file is skipped, and so
/// is anything derived from it — no interpreter grant survives its literal.
#[cfg(unix)]
#[test]
fn a_skipped_literal_takes_its_interpreter_with_it() {
    let (_t, root) = root();
    let dir = root.join("dir");
    std::fs::create_dir(&dir).unwrap();
    let link = root.join("link");
    std::os::unix::fs::symlink(&dir, &link).unwrap();
    assert!(open_exec_files(&[dir, link, root.join("missing")], &[], any, &[]).is_empty());
}

/// Review #2915 (2): the `mur` CLI deny is matched on the opened object, so
/// neither a symlink nor a hard link to a denied file gets a file rule.
#[cfg(unix)]
#[test]
fn a_denied_file_is_refused_under_any_alias() {
    let (_t, root) = root();
    let mur = root.join("bin/mur");
    std::fs::create_dir_all(mur.parent().unwrap()).unwrap();
    std::fs::write(&mur, b"#!/bin/sh\n").unwrap();
    let sym = root.join("sym");
    std::os::unix::fs::symlink(&mur, &sym).unwrap();
    let hard = root.join("hard");
    std::fs::hard_link(&mur, &hard).unwrap();
    let deny = std::slice::from_ref(&mur);
    assert!(open_exec_files(&[mur.clone(), sym, hard], deny, any, &[]).is_empty());
}

/// A denied file named as some literal's interpreter is refused too, and a
/// denied path written through a symlinked directory still matches.
#[cfg(unix)]
#[test]
fn a_denied_interpreter_and_a_denied_alias_path_are_refused() {
    let (_t, root) = root();
    let (bin, loader) = elf_with_loader(&root, "tool", "ld.so");
    let got = paths(&open_exec_files(
        std::slice::from_ref(&bin),
        std::slice::from_ref(&loader),
        any,
        &[],
    ));
    assert_eq!(got, vec![bin.clone()]);
    let alias_dir = root.join("alias");
    std::os::unix::fs::symlink(&root, &alias_dir).unwrap();
    let got = open_exec_files(
        std::slice::from_ref(&bin),
        &[alias_dir.join("tool")],
        any,
        &[],
    );
    assert!(got.is_empty(), "{:?}", paths(&got));
}

/// The interpreter is read from the descriptor that was type-checked, not by
/// reopening the path: replacing the path after the open changes nothing.
#[cfg(unix)]
#[test]
fn the_interpreter_comes_from_the_opened_file() {
    let (_t, root) = root();
    let (bin, loader) = elf_with_loader(&root, "tool", "ld.so");
    let (other, _) = elf_with_loader(&root, "other", "evil.so");
    let mut f = open_regular(&bin).expect("regular file");
    std::fs::rename(&other, &bin).unwrap();
    assert_eq!(interpreter_paths(&mut f), vec![loader]);
}

/// The policy report lists every literal as configured, but an interpreter
/// only when it was read from a literal that opens as a regular file.
#[cfg(unix)]
#[test]
fn the_report_lists_literals_and_only_derived_interpreters() {
    let (_t, root) = root();
    let (bin, loader) = elf_with_loader(&root, "tool", "ld.so");
    let gone = root.join("gone");
    assert_eq!(
        report_exec_files(&[bin.clone(), gone.clone()], any, &[]),
        vec![bin, loader, gone]
    );
}

/// Review #2915 (1): an interpreter the policy refuses (a read-protected
/// credential path) is not granted, while its literal still is.
#[test]
fn a_refused_interpreter_is_dropped_but_its_literal_kept() {
    let (_t, root) = root();
    let (bin, loader) = elf_with_loader(&root, "tool", "key");
    let not_loader = |p: &Path| p != loader;
    let got = paths(&open_exec_files(
        std::slice::from_ref(&bin),
        &[],
        not_loader,
        &[],
    ));
    assert_eq!(got, vec![bin.clone()]);
    assert_eq!(
        report_exec_files(std::slice::from_ref(&bin), not_loader, &[]),
        vec![bin]
    );
}

/// Review #2915 round 2 (A): the protected-path test is decided on the
/// interpreter that was opened, not on its path checked beforehand. The
/// check below swaps the loader for a symlink into `keys/` the moment it
/// approves the written path; the object then opened must still be refused.
#[cfg(unix)]
#[test]
fn an_interpreter_swapped_after_its_check_is_judged_on_the_opened_file() {
    let (_t, root) = root();
    let keys = root.join("keys");
    std::fs::create_dir(&keys).unwrap();
    let key = keys.join("key");
    std::fs::write(&key, b"secret").unwrap();
    let (bin, loader) = elf_with_loader(&root, "tool", "ld.so");
    let swapped = std::cell::Cell::new(false);
    let ok = |p: &Path| {
        if p.starts_with(&keys) {
            return false;
        }
        if p == loader && !swapped.replace(true) {
            std::fs::remove_file(&loader).unwrap();
            std::os::unix::fs::symlink(&key, &loader).unwrap();
        }
        true
    };
    let got = paths(&open_exec_files(std::slice::from_ref(&bin), &[], ok, &[]));
    assert!(swapped.get(), "the written path was never checked");
    assert_eq!(got, vec![bin]);
}

/// Review #2915 round 2 (C): a file first admitted as one literal's
/// interpreter still has its own interpreter read when it is a literal too,
/// so the grant set does not depend on allowlist order.
/// Linux and macOS only: elsewhere `opened_path` is unknown and refuses.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_literal_already_granted_as_an_interpreter_still_brings_its_own() {
    let (_t, root) = root();
    let (mid, inner) = elf_with_loader(&root, "mid", "inner.so");
    let outer = root.join("outer");
    std::fs::write(&outer, test_elf64_with_interp(&mid.to_string_lossy())).unwrap();
    let got = paths(&open_exec_files(
        &[outer.clone(), mid.clone()],
        &[],
        any,
        &[],
    ));
    assert_eq!(got, vec![outer, mid, inner]);
}

/// Review #2915 round 3: a hard link outside the protected paths that names
/// a protected key is refused. Every path check passes here — the written
/// and the opened path are both `root/ld.so` — so only the file identity
/// can tell it is the key.
#[cfg(unix)]
#[test]
fn a_hard_linked_credential_is_refused_as_an_interpreter() {
    let (_t, root) = root();
    let keys = root.join("keys");
    std::fs::create_dir(&keys).unwrap();
    let key = keys.join("key");
    std::fs::write(&key, b"secret").unwrap();
    let loader = root.join("ld.so");
    std::fs::hard_link(&key, &loader).unwrap();
    let bin = root.join("tool");
    std::fs::write(&bin, test_elf64_with_interp(&loader.to_string_lossy())).unwrap();
    let outside = |p: &Path| !p.starts_with(&keys);
    let protected = std::slice::from_ref(&keys);
    let got = paths(&open_exec_files(
        std::slice::from_ref(&bin),
        &[],
        outside,
        protected,
    ));
    assert_eq!(got, vec![bin.clone()]);
    assert_eq!(
        report_exec_files(std::slice::from_ref(&bin), outside, protected),
        vec![bin]
    );
}

/// A hard-linked interpreter that is not a protected file is still granted:
/// the identity check refuses keys, not every file with a second name.
/// Linux and macOS only: elsewhere `opened_path` is unknown and refuses.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_hard_linked_ordinary_interpreter_is_still_granted() {
    let (_t, root) = root();
    let keys = root.join("keys");
    std::fs::create_dir(&keys).unwrap();
    std::fs::write(keys.join("key"), b"secret").unwrap();
    let (bin, loader) = elf_with_loader(&root, "tool", "ld.so");
    std::fs::hard_link(&loader, root.join("ld.so.alias")).unwrap();
    let got = paths(&open_exec_files(
        std::slice::from_ref(&bin),
        &[],
        any,
        std::slice::from_ref(&keys),
    ));
    assert_eq!(got, vec![bin, loader]);
}

/// A protected root that cannot be read leaves a multiply-linked
/// interpreter unproven, and an unproven interpreter is refused.
#[cfg(unix)]
#[test]
fn an_unreadable_protected_root_refuses_a_hard_linked_interpreter() {
    use std::os::unix::fs::PermissionsExt;
    let (_t, root) = root();
    let keys = root.join("keys");
    std::fs::create_dir(&keys).unwrap();
    let (bin, loader) = elf_with_loader(&root, "tool", "ld.so");
    std::fs::hard_link(&loader, root.join("ld.so.alias")).unwrap();
    std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&keys).is_ok() {
        // Running as root: permissions do not stop the walk.
        std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let got = paths(&open_exec_files(
        std::slice::from_ref(&bin),
        &[],
        any,
        std::slice::from_ref(&keys),
    ));
    std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(got, vec![bin]);
}

/// Where the opened path cannot be read (`opened_path` is `None`), no
/// interpreter is granted — the literal alone is.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
#[test]
fn an_interpreter_is_refused_where_its_opened_path_is_unknown() {
    let (_t, root) = root();
    let (bin, _loader) = elf_with_loader(&root, "tool", "ld.so");
    let got = paths(&open_exec_files(std::slice::from_ref(&bin), &[], any, &[]));
    assert_eq!(got, vec![bin]);
}
