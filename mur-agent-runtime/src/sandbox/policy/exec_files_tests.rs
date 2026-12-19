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

/// The files `names` reach: canonicalized, sorted, deduplicated.
fn reached(names: &[PathBuf]) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = names
        .iter()
        .map(|p| std::fs::canonicalize(p).unwrap())
        .collect();
    v.sort();
    v.dedup();
    v
}

/// The install with everything readable, so only `unredirectable` and
/// `grantable` decide — the shape these tests were written against.
fn open_t(
    lits: &[PathBuf],
    deny: &[PathBuf],
    unredirectable: impl Fn(&Path) -> bool,
    grantable: impl Fn(&Path) -> bool,
) -> Vec<ExecFile> {
    open_exec_files(lits, deny, &judge(&unredirectable, &any, &grantable))
}

/// [`open_t`] for the report, under no deny.
fn report_t(
    lits: &[PathBuf],
    unredirectable: impl Fn(&Path) -> bool,
    grantable: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    report_exec_files(lits, &[], &judge(&unredirectable, &any, &grantable))
}

fn judge<'a>(
    unredirectable: &'a dyn Fn(&Path) -> bool,
    readable: &'a dyn Fn(&Path) -> bool,
    grantable: &'a dyn Fn(&Path) -> bool,
) -> ExecJudge<'a> {
    judge_x(unredirectable, readable, &any, grantable)
}

/// [`judge`] with the exec reach spelled out too (#2965).
fn judge_x<'a>(
    unredirectable: &'a dyn Fn(&Path) -> bool,
    readable: &'a dyn Fn(&Path) -> bool,
    executable: &'a dyn Fn(&Path) -> bool,
    grantable: &'a dyn Fn(&Path) -> bool,
) -> ExecJudge<'a> {
    ExecJudge {
        unredirectable,
        readable,
        executable,
        grantable,
    }
}

/// Linux and macOS only: elsewhere `opened_path` is unknown and refuses.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_regular_literal_is_opened_with_its_interpreter() {
    let (_t, root) = root();
    let (bin, loader) = elf_with_loader(&root, "tool", "ld.so");
    let got = paths(&open_t(std::slice::from_ref(&bin), &[], trusted, any));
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
    assert!(open_t(&[dir, link, root.join("missing")], &[], trusted, any).is_empty());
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
    assert!(open_t(&[mur.clone(), sym, hard], deny, trusted, any).is_empty());
}

/// A denied file named as some literal's interpreter is refused too, and a
/// denied path written through a symlinked directory still matches.
#[cfg(unix)]
#[test]
fn a_denied_interpreter_and_a_denied_alias_path_are_refused() {
    let (_t, root) = root();
    let (bin, loader) = elf_with_loader(&root, "tool", "ld.so");
    let got = paths(&open_t(
        std::slice::from_ref(&bin),
        std::slice::from_ref(&loader),
        trusted,
        any,
    ));
    assert_eq!(got, vec![bin.clone()]);
    let alias_dir = root.join("alias");
    std::os::unix::fs::symlink(&root, &alias_dir).unwrap();
    let got = open_t(
        std::slice::from_ref(&bin),
        &[alias_dir.join("tool")],
        trusted,
        any,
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
        report_t(&[bin.clone(), gone.clone()], trusted, any),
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
    let got = paths(&open_t(
        std::slice::from_ref(&bin),
        &[],
        trusted,
        not_loader,
    ));
    assert_eq!(got, vec![bin.clone()]);
    assert_eq!(
        report_t(std::slice::from_ref(&bin), trusted, not_loader),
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
    let got = paths(&open_t(std::slice::from_ref(&bin), &[], trusted, ok));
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
    let got = paths(&open_t(&[outer.clone(), mid.clone()], &[], trusted, any));
    assert_eq!(got, vec![outer, mid, inner]);
}

/// Review #2915 round 4: report and install agree on interpreters in both
/// directions — every installed path is reported, and every reported
/// interpreter (as written or canonical) is installed. `via.so` is a
/// symlink made before the seal into `keys/`; only the opened-path check
/// sees it is the key, so it must be in neither list.
#[cfg(unix)]
#[test]
fn the_report_and_the_install_agree_on_interpreters() {
    let (_t, root) = root();
    let keys = root.join("keys");
    std::fs::create_dir(&keys).unwrap();
    std::fs::write(keys.join("key"), b"secret").unwrap();
    let (good, good_loader) = elf_with_loader(&root, "good", "ld.so");
    let bad = root.join("bad");
    let via = root.join("via.so");
    std::os::unix::fs::symlink(keys.join("key"), &via).unwrap();
    std::fs::write(&bad, test_elf64_with_interp(&via.to_string_lossy())).unwrap();
    let outside = |p: &Path| !p.starts_with(&keys);
    let literals = [good.clone(), bad.clone()];
    let installed = paths(&open_t(&literals, &[], trusted, outside));
    let reported = report_t(&literals, trusted, outside);
    for p in &installed {
        assert!(reported.contains(p), "{p:?} installed but not reported");
    }
    let installed_canon: Vec<_> = installed
        .iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect();
    for p in reported.iter().filter(|p| !literals.contains(p)) {
        let canon = std::fs::canonicalize(p).unwrap();
        assert!(
            installed_canon.contains(&canon),
            "{p:?} reported but not installed"
        );
    }
    assert!(!reported.contains(&via), "symlinked key reported");
    // Used on every platform: where the opened path is unknown neither side
    // has the loader, elsewhere both do.
    assert_eq!(
        reported.contains(&good_loader),
        installed.contains(&good_loader)
    );
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    assert_eq!(installed, vec![good, good_loader, bad]);
}

/// Where the opened path cannot be read (`opened_path` is `None`), no
/// interpreter is granted — the literal alone is.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
#[test]
fn an_interpreter_is_refused_where_its_opened_path_is_unknown() {
    let (_t, root) = root();
    let (bin, _loader) = elf_with_loader(&root, "tool", "ld.so");
    let got = paths(&open_t(std::slice::from_ref(&bin), &[], trusted, any));
    assert_eq!(got, vec![bin]);
}

fn trusted(_: &Path) -> bool {
    true
}

/// #2921: a literal the agent can rewrite names no interpreter — its
/// `PT_INTERP` would otherwise be a read grant on any file the uid can
/// open. The literal itself is still granted, and the report agrees. A
/// symlink outside the write grant into it is judged on the opened path.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_writable_literal_keeps_its_rule_but_names_no_interpreter() {
    let (_t, root) = root();
    let work = root.join("work");
    std::fs::create_dir(&work).unwrap();
    let key = root.join("id_ed25519");
    std::fs::write(&key, b"secret").unwrap();
    let bin = work.join("tool");
    std::fs::write(&bin, test_elf64_with_interp(&key.to_string_lossy())).unwrap();
    let alias = root.join("tool-link");
    std::os::unix::fs::symlink(&bin, &alias).unwrap();
    let not_writable = |p: &Path| !p.starts_with(&work);
    for lit in [&bin, &alias] {
        let lits = std::slice::from_ref(lit);
        let installed = paths(&open_t(lits, &[], not_writable, any));
        assert_eq!(installed, vec![lit.clone()], "{}", lit.display());
        assert_eq!(report_t(lits, not_writable, any), installed);
    }
}

/// #2921: a literal is held to the same protected-path test as an
/// interpreter — its rule carries `ReadFile`. One written under `keys/`,
/// and one outside it whose symlink resolves into `keys/`, are both
/// refused by the install, and the report agrees.
#[cfg(unix)]
#[test]
fn a_literal_in_a_protected_path_is_refused_under_any_alias() {
    let (_t, root) = root();
    let keys = root.join("keys");
    std::fs::create_dir(&keys).unwrap();
    let (inside, _) = elf_with_loader(&keys, "tool", "ld.so");
    let via = root.join("tool-link");
    std::os::unix::fs::symlink(&inside, &via).unwrap();
    let (good, _) = elf_with_loader(&root, "good", "good-ld.so");
    let outside = |p: &Path| !p.starts_with(&keys);
    for lit in [&inside, &via] {
        let lits = std::slice::from_ref(lit);
        let installed = paths(&open_t(lits, &[], trusted, outside));
        assert!(
            installed.is_empty(),
            "{} installed: {installed:?}",
            lit.display()
        );
        assert!(
            report_t(lits, trusted, outside).is_empty(),
            "{}",
            lit.display()
        );
    }
    let lits = std::slice::from_ref(&good);
    assert!(paths(&open_t(lits, &[], trusted, outside)).contains(&good));
}

/// #2931 review item 1: where the bound object's path is unknown, the
/// literal is refused even when its written path passes — the same
/// fail-closed rule an interpreter gets. A known path is judged as before.
#[test]
fn a_literal_whose_opened_path_is_unknown_is_refused() {
    let keys = Path::new("/protected/keys");
    let outside = |p: &Path| !p.starts_with(keys);
    let lit = Path::new("/usr/bin/tool");
    assert!(refused_on(lit, None, &outside), "unknown path must refuse");
    assert!(!refused_on(lit, Some(lit), &outside));
    assert!(refused_on(lit, Some(&keys.join("tool")), &outside));
    assert!(refused_on(&keys.join("tool"), Some(lit), &outside));
}

/// #2931 review: a literal that does not open is still judged on its
/// written path, so the report never lists one inside a protected path.
#[test]
fn the_report_refuses_an_unopenable_literal_in_a_protected_path() {
    let (_t, root) = root();
    let keys = root.join("keys");
    let outside = |p: &Path| !p.starts_with(&keys);
    let hidden = keys.join("missing-tool");
    let gone = root.join("missing-tool");
    assert_eq!(
        report_t(&[hidden, gone.clone()], trusted, outside),
        vec![gone]
    );
}

/// #2931 re-review: an untrusted alias of a file does not use up its
/// expansion. A symlink in a writable directory names no interpreter, but
/// the trusted real path of the same file still does, in either allowlist
/// order, and the report agrees.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn an_untrusted_alias_does_not_block_the_trusted_path_from_its_interpreter() {
    let (_t, root) = root();
    let work = root.join("work");
    std::fs::create_dir(&work).unwrap();
    let (bin, loader) = elf_with_loader(&root, "tool", "ld.so");
    let alias = work.join("tool-link");
    std::os::unix::fs::symlink(&bin, &alias).unwrap();
    let not_writable = |p: &Path| !p.starts_with(&work);
    // Alias-first is the order that caught the bug: the alias marked the
    // file expanded before the trusted path reached it. Bin-first passed
    // with or without the fix; it stays to pin both orders. Keep both.
    for lits in [[alias.clone(), bin.clone()], [bin.clone(), alias.clone()]] {
        let installed = paths(&open_t(&lits, &[], not_writable, any));
        let reported = report_t(&lits, not_writable, any);
        assert!(
            installed.contains(&loader),
            "{lits:?}: install lost the loader"
        );
        // The install binds each file once and the report lists every name
        // (documented on `report_exec_files`), so compare the files reached.
        assert_eq!(
            reached(&installed),
            reached(&reported),
            "{lits:?}: report and install reach different files"
        );
    }
}

/// #2924: the report reads the install's judgement under the same `deny`,
/// so a denied `mur` CLI file — or an alias of it — is never reported as
/// reachable while the install drops it.
#[cfg(unix)]
#[test]
fn the_report_drops_what_the_deny_drops() {
    let (_t, root) = root();
    let mur = root.join("bin/mur");
    std::fs::create_dir_all(mur.parent().unwrap()).unwrap();
    std::fs::write(&mur, b"#!/bin/sh\n").unwrap();
    let alias = root.join("alias");
    std::os::unix::fs::symlink(&mur, &alias).unwrap();
    let ok = root.join("ok");
    std::fs::write(&ok, b"#!/bin/sh\n").unwrap();
    let lits = [mur.clone(), alias, ok.clone()];
    let deny = std::slice::from_ref(&mur);
    let j = judge(&trusted, &any, &any);
    let installed = paths(&open_exec_files(&lits, deny, &j));
    assert_eq!(installed, vec![ok.clone()]);
    assert_eq!(report_exec_files(&lits, deny, &j), installed);
}

/// #2931 review (Critical): the literal rule carries `ReadFile`, so a
/// literal whose name the agent can redirect — here a symlink under a
/// write grant — binds only a file already readable through a directory
/// grant. Pointed at a key outside every grant it is refused by install
/// and report alike; pointed at a readable file it is kept. A trusted name
/// needs no such test.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_redirectable_literal_binds_only_a_file_already_readable() {
    let (_t, root) = root();
    let work = root.join("work");
    let usr = root.join("usr");
    std::fs::create_dir(&work).unwrap();
    std::fs::create_dir(&usr).unwrap();
    let key = root.join("id_ed25519");
    std::fs::write(&key, b"secret").unwrap();
    let tool = usr.join("tool");
    std::fs::write(&tool, b"#!/bin/sh\n").unwrap();
    let link = work.join("tool");
    let not_writable = |p: &Path| !p.starts_with(&work);
    let readable = |p: &Path| p.starts_with(&work) || p.starts_with(&usr);
    let j = judge(&not_writable, &readable, &any);
    let lits = std::slice::from_ref(&link);

    std::os::unix::fs::symlink(&key, &link).unwrap();
    assert!(open_exec_files(lits, &[], &j).is_empty());
    assert!(report_exec_files(lits, &[], &j).is_empty());

    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&tool, &link).unwrap();
    assert_eq!(paths(&open_exec_files(lits, &[], &j)), vec![link.clone()]);
    assert_eq!(report_exec_files(lits, &[], &j), vec![link.clone()]);

    // A name the agent cannot redirect is not held to readability.
    let outside = root.join("key-literal");
    std::os::unix::fs::symlink(&key, &outside).unwrap();
    let lits = std::slice::from_ref(&outside);
    assert_eq!(
        paths(&open_exec_files(lits, &[], &j)),
        vec![outside.clone()]
    );
}

/// #2965 (#2931 review, High): the rule carries `Execute` as well as
/// `ReadFile`, so a redirectable name binds only a file the agent can
/// already read *and* execute. In Strict read grants carry no `Execute`:
/// a link into a readable-only tree is refused by install and report
/// alike, and kept once that tree is also executable.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_redirectable_name_binds_only_a_file_already_executable() {
    let (_t, root) = root();
    let work = root.join("work");
    let usr = root.join("usr");
    std::fs::create_dir(&work).unwrap();
    std::fs::create_dir(&usr).unwrap();
    let tool = usr.join("tool");
    std::fs::write(&tool, b"#!/bin/sh\n").unwrap();
    let link = work.join("tool");
    std::os::unix::fs::symlink(&tool, &link).unwrap();
    let lits = std::slice::from_ref(&link);
    let not_writable = |p: &Path| !p.starts_with(&work);
    let readable = |p: &Path| p.starts_with(&usr);
    let nothing = |_: &Path| false;

    let strict = judge_x(&not_writable, &readable, &nothing, &any);
    assert!(open_exec_files(lits, &[], &strict).is_empty());
    assert!(report_exec_files(lits, &[], &strict).is_empty());

    let exec = judge_x(&not_writable, &readable, &readable, &any);
    assert_eq!(
        paths(&open_exec_files(lits, &[], &exec)),
        vec![link.clone()]
    );
    assert_eq!(report_exec_files(lits, &[], &exec), vec![link.clone()]);

    // Executable but not readable is refused too: both rights must be held.
    let exec_only = judge_x(&not_writable, &nothing, &readable, &any);
    assert!(open_exec_files(lits, &[], &exec_only).is_empty());
}

/// #2931 re-review (blocking): a trusted literal whose `PT_INTERP` names a
/// path the agent can redirect — `work/ld.so`, a symlink in a write grant —
/// binds that interpreter only if the file it opens is already readable.
/// The interpreter rule carries `ReadFile`, so otherwise repointing the link
/// before the seal is a read grant on any file the uid can open.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_redirectable_interpreter_binds_only_a_file_already_readable() {
    let (_t, root) = root();
    let work = root.join("work");
    std::fs::create_dir(&work).unwrap();
    let secret = root.join("notes.txt");
    std::fs::write(&secret, b"private").unwrap();
    let loader = work.join("ld.so");
    std::os::unix::fs::symlink(&secret, &loader).unwrap();
    let bin = root.join("tool");
    std::fs::write(&bin, test_elf64_with_interp(&loader.to_string_lossy())).unwrap();
    let lits = std::slice::from_ref(&bin);
    let not_writable = |p: &Path| !p.starts_with(&work);
    let not_secret = |p: &Path| p != secret.as_path();
    let refused = open_exec_files(lits, &[], &judge(&not_writable, &not_secret, &any));
    assert_eq!(paths(&refused), vec![bin.clone()]);
    assert_eq!(
        report_exec_files(lits, &[], &judge(&not_writable, &not_secret, &any)),
        paths(&refused)
    );
    let granted = open_exec_files(lits, &[], &judge(&not_writable, &any, &any));
    assert_eq!(paths(&granted), vec![bin.clone(), loader.clone()]);
}

/// #2931 council review: a name `unredirectable` accepts still binds only a
/// file already readable when the object it actually opened is not trusted
/// — the shape of a link swapped between the path walk and the open. The
/// stub trusts every path but the secret, so only the fd check can refuse.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_trusted_name_is_judged_on_the_file_it_opened() {
    let (_t, root) = root();
    let secret = root.join("notes.txt");
    std::fs::write(&secret, b"private").unwrap();
    let loader = root.join("ld.so");
    std::os::unix::fs::symlink(&secret, &loader).unwrap();
    let bin = root.join("tool");
    std::fs::write(&bin, test_elf64_with_interp(&loader.to_string_lossy())).unwrap();
    let alias = root.join("alias");
    std::os::unix::fs::symlink(&secret, &alias).unwrap();
    let lits = vec![bin.clone(), alias];
    let not_secret = |p: &Path| p != secret.as_path();
    let j = judge(&not_secret, &not_secret, &any);
    let installed = open_exec_files(&lits, &[], &j);
    assert_eq!(paths(&installed), vec![bin.clone()]);
    assert_eq!(report_exec_files(&lits, &[], &j), paths(&installed));
}

/// #2931 qa review, Critical: a hard-linked literal the uid *owns* names no
/// interpreter even at mode 0555 — the owner may `chmod u+w` it, rewrite its
/// `PT_INTERP` and `chmod` it back, and Landlock does not restrict `chmod`.
/// Owner-writable is refused alike, install and report. The verdict is the
/// file as it stands at the seal, not its history (`link_trust`): with the
/// second name gone a later seal finds one name and grants the interpreter,
/// which is the point-in-time behaviour pinned here, not a claim that the
/// contents are unchanged. (A multi-name file another uid
/// owns is covered by `link_trust`'s verdict tests: a test cannot create one
/// without root.)
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_hard_linked_literal_the_uid_owns_names_no_interpreter_at_any_mode() {
    use std::os::unix::fs::PermissionsExt;
    let (_t, root) = root();
    let (bin, loader) = elf_with_loader(&root, "tool", "ld.so");
    let second = root.join("other-name");
    std::fs::hard_link(&bin, &second).unwrap();
    let lits = std::slice::from_ref(&bin);
    for mode in [0o555, 0o755] {
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(
            paths(&open_t(lits, &[], trusted, any)),
            vec![bin.clone()],
            "{mode:o}"
        );
        assert_eq!(report_t(lits, trusted, any), vec![bin.clone()], "{mode:o}");
    }
    std::fs::remove_file(&second).unwrap();
    assert_eq!(
        paths(&open_t(lits, &[], trusted, any)),
        vec![bin.clone(), loader]
    );
}

/// #2931 review: a literal unlinked after it was opened has no name left to
/// judge, so it names no interpreter.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_literal_unlinked_after_open_names_no_interpreter() {
    let (_t, root) = root();
    let (bin, _loader) = elf_with_loader(&root, "tool", "ld.so");
    let f = open_regular(&bin).unwrap();
    std::fs::remove_file(&bin).unwrap();
    assert_eq!(file_stat(&f).unwrap().nlink, 0);
    assert!(!literal_trusted(&bin, &f, &trusted));
}

/// A symlink loop in a literal's path has no answer: it is refused, and the
/// walk ends instead of hanging.
#[cfg(unix)]
#[test]
fn a_symlink_loop_in_a_literal_path_is_refused_not_followed_forever() {
    let (_t, root) = root();
    let (a, b) = (root.join("loop-a"), root.join("loop-b"));
    std::os::unix::fs::symlink(&b, &a).unwrap();
    std::os::unix::fs::symlink(&a, &b).unwrap();
    let lit = a.join("tool");
    assert!(crate::sandbox::policy::symlink_walk::walk_symlinks(&lit).is_none());
    let policy = crate::sandbox::SandboxPolicy::default();
    assert!(!policy.name_unredirectable(&lit));
    let lits = std::slice::from_ref(&lit);
    assert!(paths(&open_t(lits, &[], |p| policy.name_unredirectable(p), any)).is_empty());
}
