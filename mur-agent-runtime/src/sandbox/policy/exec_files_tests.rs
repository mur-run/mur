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

#[test]
fn a_regular_literal_is_opened_with_its_interpreter() {
    let (_t, root) = root();
    let (bin, loader) = elf_with_loader(&root, "tool", "ld.so");
    let got = paths(&open_exec_files(std::slice::from_ref(&bin), &[], any));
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
    assert!(open_exec_files(&[dir, link, root.join("missing")], &[], any).is_empty());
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
    assert!(open_exec_files(&[mur.clone(), sym, hard], deny, any).is_empty());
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
    ));
    assert_eq!(got, vec![bin.clone()]);
    let alias_dir = root.join("alias");
    std::os::unix::fs::symlink(&root, &alias_dir).unwrap();
    let got = open_exec_files(std::slice::from_ref(&bin), &[alias_dir.join("tool")], any);
    assert!(got.is_empty(), "{:?}", paths(&got));
}

/// The interpreter is read from the descriptor that was type-checked, not by
/// reopening the path: replacing the path after the open changes nothing.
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
        report_exec_files(&[bin.clone(), gone.clone()], any),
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
    ));
    assert_eq!(got, vec![bin.clone()]);
    assert_eq!(
        report_exec_files(std::slice::from_ref(&bin), not_loader),
        vec![bin]
    );
}
