use super::checkpoint::*;
use super::reclaim::*;
use super::reclaim_tests::{DEAD_PID, repo, set_owner};
use super::{BASE_FILE, TreeClone, TurnTrack, common_git_dir};
use std::path::{Path, PathBuf};
use std::time::Duration;

const CAP: u64 = 1 << 20;

fn modes() -> Vec<TreeClone> {
    vec![
        TreeClone::Copy,
        #[cfg(target_os = "macos")]
        TreeClone::ApfsClone,
    ]
}

/// A track holding `d/x`, `d/sub/y`, an empty `d/empty`, and `a.txt`.
fn track(project: &Path, mode: TreeClone) -> TurnTrack {
    let t = TurnTrack::create(project, "turn-ck", mode).unwrap();
    std::fs::create_dir_all(t.path().join("d/sub")).unwrap();
    std::fs::create_dir_all(t.path().join("d/empty")).unwrap();
    std::fs::write(t.path().join("d/x"), "xx").unwrap();
    std::fs::write(t.path().join("d/sub/y"), "yyy").unwrap();
    t
}

fn at(t: &TurnTrack, rels: &[&str]) -> Vec<PathBuf> {
    rels.iter().map(|r| t.path().join(r)).collect()
}

fn git_dir(t: &TurnTrack) -> PathBuf {
    let common = common_git_dir(t.project()).unwrap();
    common.join("worktrees").join(t.path().file_name().unwrap())
}

fn leftovers(t: &TurnTrack) -> usize {
    std::fs::read_dir(git_dir(t).join(CHECKPOINT_DIR)).map_or(0, |d| d.count())
}

fn read(p: PathBuf) -> String {
    std::fs::read_to_string(p).unwrap()
}

#[test]
fn round_trip_brings_back_bytes_dirs_and_modes() {
    for mode in modes() {
        let (_td, p) = repo();
        let t = track(&p, mode);
        assert_eq!(t.clone_mode(), Some(mode));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::Permissions::from_mode;
            std::fs::set_permissions(t.path().join("d/x"), m(0o750)).unwrap();
            std::fs::set_permissions(t.path().join("d/sub"), m(0o700)).unwrap();
        }
        let id = t
            .checkpoint("h1", &at(&t, &["d", "a.txt", "d/x"]), CAP)
            .unwrap();
        std::fs::remove_dir_all(t.path().join("d")).unwrap();
        std::fs::remove_file(t.path().join("a.txt")).unwrap();
        t.restore(&id, true).unwrap();
        assert_eq!(read(t.path().join("d/x")), "xx");
        assert_eq!(read(t.path().join("d/sub/y")), "yyy");
        assert_eq!(read(t.path().join("a.txt")), "a");
        assert!(t.path().join("d/empty").is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bits = |r: &str| {
                let m = std::fs::metadata(t.path().join(r)).unwrap();
                m.permissions().mode() & 0o777
            };
            assert_eq!((bits("d/x"), bits("d/sub")), (0o750, 0o700));
        }
    }
}

#[test]
fn it_lives_in_the_git_dir_and_goes_with_the_track() {
    let (_td, p) = repo();
    let t = track(&p, TreeClone::Copy);
    let before = t.diff_files().unwrap();
    t.checkpoint("h1", &at(&t, &["d"]), CAP).unwrap();
    assert!(git_dir(&t).join(CHECKPOINT_DIR).join("h1").is_dir());
    assert_eq!(t.diff_files().unwrap(), before, "not a changed file");
    let g = git_dir(&t);
    t.destroy().unwrap();
    assert!(!g.exists());
}

#[test]
fn a_stale_track_with_a_checkpoint_is_still_reclaimed() {
    let (td, p) = repo();
    let t = track(&p, TreeClone::Copy);
    t.checkpoint("h1", &at(&t, &["d"]), CAP).unwrap();
    set_owner(&t, &format!("{{\"pid\":{DEAD_PID}}}"));
    let stale = stale_tracks(&p, Duration::ZERO).unwrap();
    assert_eq!(stale.len(), 1);
    reclaim(&p, &stale[0], &td.path().join("saved.patch")).unwrap();
    assert!(!t.path().exists());
}

#[test]
fn a_missing_path_is_recorded_and_not_created() {
    let (_td, p) = repo();
    let t = track(&p, TreeClone::Copy);
    t.checkpoint("mix", &at(&t, &["a.txt", "nope"]), CAP)
        .unwrap();
    std::fs::remove_file(t.path().join("a.txt")).unwrap();
    t.restore("mix", true).unwrap();
    assert_eq!(read(t.path().join("a.txt")), "a");
    assert!(!t.path().join("nope").exists());
    t.checkpoint("none", &at(&t, &["nope", "no/pe"]), CAP)
        .unwrap();
    t.restore("none", true).unwrap();
    assert!(!t.path().join("no").exists());
}

#[test]
fn over_the_cap_writes_nothing() {
    let (_td, p) = repo();
    let t = track(&p, TreeClone::Copy);
    let r = t.checkpoint("h1", &at(&t, &["d"]), 4);
    assert!(
        matches!(r, Err(CheckpointError::OverCap { bytes: 5, cap: 4 })),
        "{r:?}"
    );
    assert_eq!(leftovers(&t), 0);
    t.checkpoint("h1", &at(&t, &["d"]), 5)
        .expect("exactly the cap fits");
}

#[test]
fn a_bad_id_or_an_outside_path_is_refused() {
    let (_td, p) = repo();
    let t = track(&p, TreeClone::Copy);
    for id in ["", "..", "a/b", "a.partial", "a b"] {
        let r = t.checkpoint(id, &at(&t, &["d"]), CAP);
        assert!(
            matches!(r, Err(CheckpointError::InvalidId(_))),
            "{id:?} {r:?}"
        );
        assert!(matches!(
            t.restore(id, true),
            Err(CheckpointError::InvalidId(_))
        ));
    }
    for bad in [
        p.join("a.txt"),
        t.path().to_path_buf(),
        t.path().join("d/../../x"),
    ] {
        let r = t.checkpoint("h1", std::slice::from_ref(&bad), CAP);
        assert!(
            matches!(r, Err(CheckpointError::OutsideTrack(_))),
            "{bad:?} {r:?}"
        );
    }
    assert_eq!(leftovers(&t), 0);
}

#[cfg(unix)]
#[test]
fn symlinks_and_a_failed_copy_leave_nothing() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let (_td, p) = repo();
    let t = track(&p, TreeClone::Copy);
    symlink(t.path().join("d"), t.path().join("link")).unwrap();
    for bad in ["link", "link/x"] {
        let r = t.checkpoint("h1", &at(&t, &[bad]), CAP);
        assert!(matches!(r, Err(CheckpointError::Symlink(_))), "{bad} {r:?}");
    }
    let locked = t.path().join("d/sub/y");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads anything; there is no failure to provoke then.
    if std::fs::read(&locked).is_err() {
        let r = t.checkpoint("h1", &at(&t, &["d"]), CAP);
        assert!(matches!(r, Err(CheckpointError::Io(_))), "{r:?}");
    }
    assert_eq!(leftovers(&t), 0);
}

/// A parent swapped for a symlink after the checkpoint must not redirect the
/// restore out of the track.
#[cfg(unix)]
#[test]
fn restore_refuses_a_parent_that_became_a_symlink() {
    let (td, p) = repo();
    let t = track(&p, TreeClone::Copy);
    t.checkpoint("h1", &at(&t, &["d/x"]), CAP).unwrap();
    let elsewhere = td.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::remove_dir_all(t.path().join("d")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, t.path().join("d")).unwrap();
    assert!(matches!(
        t.restore("h1", true),
        Err(CheckpointError::Symlink(_))
    ));
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
}

#[test]
fn the_mode_survives_reopen_and_an_old_sentinel_is_unsupported() {
    let (_td, p) = repo();
    let t = track(&p, TreeClone::Copy);
    let again = TurnTrack::open(&p, "turn-ck").unwrap();
    assert_eq!(again.clone_mode(), Some(TreeClone::Copy));
    let f = git_dir(&t).join(BASE_FILE);
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&f).unwrap()).unwrap();
    v.as_object_mut()
        .unwrap()
        .remove("clone")
        .expect("persisted");
    std::fs::write(&f, v.to_string()).unwrap();
    let old = TurnTrack::open(&p, "turn-ck").unwrap();
    assert_eq!(old.clone_mode(), None);
    let r = old.checkpoint("h1", &at(&t, &["d"]), CAP);
    assert!(matches!(r, Err(CheckpointError::Unsupported)), "{r:?}");
}

/// Content written after the released delete is not the reviewer's to lose.
#[test]
fn restore_refuses_to_replace_newer_content_unless_told_to() {
    let (_td, p) = repo();
    for mode in modes() {
        let t = track(&p, mode);
        t.checkpoint("h1", &at(&t, &["d", "a.txt"]), CAP).unwrap();
        std::fs::remove_dir_all(t.path().join("d")).unwrap();
        std::fs::remove_file(t.path().join("a.txt")).unwrap();
        std::fs::create_dir(t.path().join("d")).unwrap();
        std::fs::write(t.path().join("d/x"), "new").unwrap();
        std::fs::write(t.path().join("d/extra"), "more").unwrap();
        match t.restore("h1", false) {
            Err(CheckpointError::Changed(c)) => {
                assert_eq!(c, [PathBuf::from("d/extra"), PathBuf::from("d/x")]);
            }
            r => panic!("{r:?}"),
        }
        assert_eq!(read(t.path().join("d/x")), "new");
        assert!(!t.path().join("a.txt").exists(), "nothing half restored");

        t.restore("h1", true).unwrap();
        assert_eq!(read(t.path().join("d/x")), "xx");
        assert_eq!(read(t.path().join("a.txt")), "a");
        assert!(!t.path().join("d/extra").exists());
        t.destroy().unwrap();
    }
}

/// A delete that only got part of the way leaves nothing new to protect.
#[test]
fn unchanged_leftovers_do_not_block_a_restore() {
    let (_td, p) = repo();
    let t = track(&p, TreeClone::Copy);
    t.checkpoint("h1", &at(&t, &["d"]), CAP).unwrap();
    std::fs::remove_file(t.path().join("d/sub/y")).unwrap();
    t.restore("h1", false).unwrap();
    assert_eq!(read(t.path().join("d/sub/y")), "yyy");
}

#[test]
fn a_restore_that_fails_midway_puts_the_current_content_back() {
    let (_td, p) = repo();
    let t = track(&p, TreeClone::Copy);
    t.checkpoint("h1", &at(&t, &["a.txt", "d"]), CAP).unwrap();
    std::fs::write(t.path().join("a.txt"), "newer").unwrap();
    std::fs::write(t.path().join("d/x"), "new").unwrap();
    let before = t.diff_files().unwrap();
    // The copy of `d/sub/y` fails after `a.txt` and `d/x` were copied.
    let saved = git_dir(&t).join(CHECKPOINT_DIR).join("h1/files/d/sub/y");
    std::fs::remove_file(saved).unwrap();
    t.restore("h1", true).unwrap_err();
    assert_eq!(read(t.path().join("a.txt")), "newer");
    assert_eq!(read(t.path().join("d/x")), "new");
    assert_eq!(read(t.path().join("d/sub/y")), "yyy");
    assert_eq!(t.diff_files().unwrap(), before, "nothing left behind");
}

#[test]
fn a_track_is_open_until_its_owner_releases_it() {
    let (_td, p) = repo();
    let t = track(&p, TreeClone::Copy);
    assert!(t.is_open());
    t.release().unwrap();
    assert!(!t.is_open());
    set_owner(&t, &format!("{{\"pid\":{DEAD_PID}}}"));
    assert!(!t.is_open(), "its runtime died");
}

/// The checkpoint dies with the track, so a file the turn undo would skip is
/// refused up front, also when it is nested in a deleted directory.
#[test]
fn a_file_the_turn_undo_would_skip_is_refused() {
    let (_td, p) = repo();
    std::fs::create_dir(p.join("k")).unwrap();
    std::fs::write(p.join("k/plain"), "ok").unwrap();
    let key = "-----BEGIN RSA PRIVATE KEY-----\nabc\n";
    std::fs::write(p.join("k/key.pem"), key).unwrap();
    #[cfg(unix)]
    {
        std::fs::create_dir(p.join("l")).unwrap();
        std::os::unix::fs::symlink("../a.txt", p.join("l/link")).unwrap();
    }
    let t = track(&p, TreeClone::Copy);
    // The project's copy is what counts: the track's is clean by now.
    std::fs::write(t.path().join("k/key.pem"), "clean").unwrap();
    let mut cases = vec![("k", "k/key.pem"), ("k/key.pem", "k/key.pem")];
    if cfg!(unix) {
        cases.push(("l", "l/link"));
    }
    for (target, named) in cases {
        match t.checkpoint("h1", &at(&t, &[target]), CAP) {
            Err(CheckpointError::NotUndoable(f, _)) => assert_eq!(f, PathBuf::from(named)),
            r => panic!("{target}: {r:?}"),
        }
    }
    assert_eq!(leftovers(&t), 0);
    t.checkpoint("h1", &at(&t, &["k/plain"]), CAP)
        .expect("its neighbour is still fine");
}
