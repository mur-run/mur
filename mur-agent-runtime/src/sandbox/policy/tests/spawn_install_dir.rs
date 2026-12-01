//! #2673: a bare MUR name in `processes.spawn` also grants the copy beside
//! the running runtime — the Hub bundle's `MacOS/` dir is in no search dir —
//! without widening anything else.

use super::*;
use crate::sandbox::policy::spawn::grant_install_dir_sibling;

#[test]
#[cfg(not(target_os = "windows"))]
fn a_bare_mur_name_grants_the_copy_in_the_install_dir() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let install = tmp.path().canonicalize().unwrap();
    let own = make_fake_executable(&install, "mur");
    // A grant the search dirs already produced must survive untouched.
    let from_search_dir = PathBuf::from("/opt/homebrew/bin/mur");
    let mut paths = vec![from_search_dir.clone()];

    assert!(grant_install_dir_sibling(Some(&install), "mur", &mut paths));
    assert_eq!(paths, vec![from_search_dir, own.canonicalize().unwrap()]);

    // Idempotent: a second pass adds nothing.
    assert!(grant_install_dir_sibling(Some(&install), "mur", &mut paths));
    assert_eq!(paths.len(), 2);
}

#[test]
#[cfg(not(target_os = "windows"))]
fn non_mur_names_paths_and_missing_copies_grant_nothing() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let install = tmp.path().canonicalize().unwrap();
    make_fake_executable(&install, "git");
    make_fake_executable(&install, "mur-hub-gui");
    let mut paths = Vec::new();

    // Not a MUR binary, even though it sits in the install dir.
    assert!(!grant_install_dir_sibling(
        Some(&install),
        "git",
        &mut paths
    ));
    // The Hub GUI is never a spawn target via this route.
    assert!(!grant_install_dir_sibling(
        Some(&install),
        "mur-hub-gui",
        &mut paths
    ));
    // A MUR name with no copy beside the runtime.
    assert!(!grant_install_dir_sibling(
        Some(&install),
        "mur-research-gateway",
        &mut paths
    ));
    // An absolute entry is resolved elsewhere, never re-rooted here.
    let abs = install.join("mur");
    assert!(!grant_install_dir_sibling(
        Some(&install),
        abs.to_str().unwrap(),
        &mut paths
    ));
    // No resolvable install dir: fail closed.
    assert!(!grant_install_dir_sibling(None, "mur", &mut paths));
    assert!(paths.is_empty());
}
