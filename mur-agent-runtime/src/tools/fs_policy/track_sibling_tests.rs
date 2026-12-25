//! An explicit `bash` cwd that names another checkout nested in the project
//! (a sibling `.worktrees/<name>`), while the turn is inside a track.

use super::SessionCwd;
use std::path::{Path, PathBuf};

const TURN: &str = "t1";

/// A project with a track open for [`TURN`], plus the table under test.
struct Fixture {
    _tmp: tempfile::TempDir,
    project: PathBuf,
    track: PathBuf,
    cwd: SessionCwd,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let project = std::fs::canonicalize(tmp.path()).unwrap();
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::create_dir_all(project.join("src")).unwrap();
    let track = project.join(".worktrees/turn-1");
    checkout_at(&track);
    std::fs::create_dir_all(track.join("src")).unwrap();
    let cwd = SessionCwd::new(project.clone());
    cwd.begin_turn(TURN, None, Some(project.clone()));
    cwd.enter_track(TURN, project.clone(), track.clone());
    Fixture {
        _tmp: tmp,
        project,
        track,
        cwd,
    }
}

/// A directory with its own `.git` file, as a linked worktree has.
fn checkout_at(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(".git"), "gitdir: elsewhere\n").unwrap();
}

fn set(cwd: &SessionCwd, dir: PathBuf) -> PathBuf {
    let cwd = cwd.clone();
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(
            crate::tools::bash_jobs::CURRENT_TASK_ID
                .scope(TURN.to_string(), async move { cwd.set(dir) }),
        )
}

/// The track holds the project's files, not its sibling worktrees. Re-rooting
/// one gave `<track>/.worktrees/<name>`, which never exists, so every command
/// died with "spawn failed: No such file or directory".
#[test]
fn a_sibling_worktree_is_used_as_named() {
    let f = fixture();
    let sibling = f.project.join(".worktrees/fix-1");
    checkout_at(&sibling);
    std::fs::create_dir_all(sibling.join("src")).unwrap();

    assert_eq!(set(&f.cwd, sibling.clone()), sibling);
    assert_eq!(set(&f.cwd, sibling.join("src")), sibling.join("src"));
}

/// The exemption must not become a way out of the track: a path that only
/// passes through a sibling and ends in the project is still the project.
#[test]
fn a_path_back_into_the_project_does_not_escape_the_track() {
    let f = fixture();
    checkout_at(&f.project.join(".worktrees/fix-1"));

    let sneaky = f.project.join(".worktrees/fix-1/../../src");
    let got = set(&f.cwd, sneaky);
    assert!(got.starts_with(&f.track), "{}", got.display());
}

/// The same escape through a symlink inside the sibling.
#[cfg(unix)]
#[test]
fn a_symlink_back_into_the_project_does_not_escape_the_track() {
    let f = fixture();
    let sibling = f.project.join(".worktrees/fix-1");
    checkout_at(&sibling);
    std::os::unix::fs::symlink(f.project.join("src"), sibling.join("back")).unwrap();

    let got = set(&f.cwd, sibling.join("back"));
    assert!(got.starts_with(&f.track), "{}", got.display());
}

/// A nested checkout the track does have a directory for (a submodule) keeps
/// the redirect, so writes there stay in the track's diff.
#[test]
fn a_nested_checkout_present_in_the_track_is_still_redirected() {
    let f = fixture();
    checkout_at(&f.project.join("vendor/lib"));
    std::fs::create_dir_all(f.track.join("vendor/lib")).unwrap();

    assert_eq!(
        set(&f.cwd, f.project.join("vendor/lib")),
        f.track.join("vendor/lib")
    );
}

/// A project directory that is merely missing from the track (untracked, or
/// ignored) is not another checkout; it must not leak out of the track.
#[test]
fn a_project_dir_missing_from_the_track_is_still_redirected() {
    let f = fixture();
    std::fs::create_dir_all(f.project.join("untracked")).unwrap();

    assert_eq!(
        set(&f.cwd, f.project.join("untracked")),
        f.track.join("untracked")
    );
}
