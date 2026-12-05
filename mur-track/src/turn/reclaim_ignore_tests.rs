//! `--ignore-opaque` (#2723): vouching for listed opaque processes, and
//! what the rescan before each delete does when the world changed.

use super::occupied::testing;
use super::reclaim::*;
use super::{TreeClone, TurnTrack, WORKTREES_DIR};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

/// The vouch for pid `pid` under token `token`, as the CLI would parse it.
fn v(pid: u32, token: &str) -> Vouch {
    format!("{pid}:{token}").parse().unwrap()
}

fn repo() -> (tempfile::TempDir, PathBuf) {
    testing::ignore_opaque_processes();
    let td = tempfile::tempdir().unwrap();
    for args in [
        &["init", "-q"][..],
        &["commit", "-q", "--allow-empty", "-m", "init"][..],
    ] {
        let out = Command::new("git")
            .args(args)
            .current_dir(td.path())
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let root = super::canonicalize(td.path()).unwrap();
    (td, root)
}

/// #2723 `--ignore-opaque`: vouching for the one opaque process frees the
/// tracks it was blocking; nothing is reported blocked.
#[test]
fn ignoring_the_listed_opaque_pid_frees_its_tracks() {
    let (_td, p) = repo();
    let t = TurnTrack::create(&p, "turn-vouched", TreeClone::Copy).unwrap();
    t.release().unwrap();
    testing::pretend_scan_blind(
        vec![OpaqueProcess {
            pid: 4242,
            name: Some("login".into()),
            token: Some(format!("{:x}", 1)),
        }],
        false,
    );
    let found = survey_ignoring(&p, Duration::ZERO, &[v(4242, "1")]).unwrap();
    assert_eq!(found.stale.len(), 1);
    assert!(found.blocked.is_empty() && found.opaque.is_empty());
    assert!(!found.scan_failed);
}

/// A pid the scan did not list is refused: the user must be excusing what
/// they were shown, not guessing.
#[test]
fn ignoring_an_unlisted_pid_is_an_error() {
    let (_td, p) = repo();
    let t = TurnTrack::create(&p, "turn-guess", TreeClone::Copy).unwrap();
    t.release().unwrap();
    testing::pretend_scan_blind(
        vec![OpaqueProcess {
            pid: 4242,
            name: None,
            token: Some(format!("{:x}", 1)),
        }],
        false,
    );
    let err = survey_ignoring(&p, Duration::ZERO, &[v(4242, "1"), v(9999, "1")]).unwrap_err();
    assert!(format!("{err:#}").contains("pid 9999"), "{err:#}");
    assert!(t.path().exists());
}

/// Vouching for every named pid does not override a read failure.
#[test]
fn ignoring_opaque_pids_never_overrides_a_failed_read() {
    let (_td, p) = repo();
    let t = TurnTrack::create(&p, "turn-failed", TreeClone::Copy).unwrap();
    t.release().unwrap();
    testing::pretend_scan_blind(
        vec![OpaqueProcess {
            pid: 4242,
            name: None,
            token: Some(format!("{:x}", 1)),
        }],
        true,
    );
    let found = survey_ignoring(&p, Duration::ZERO, &[v(4242, "1")]).unwrap();
    assert!(found.stale.is_empty());
    assert_eq!(found.blocked.len(), 1);
    assert!(found.scan_failed);
}

fn login(id: u64) -> OpaqueProcess {
    OpaqueProcess {
        pid: 4242,
        name: Some("login".into()),
        token: Some(format!("{id:x}")),
    }
}

/// Survey with `login` vouched for, then reclaim while the rescan sees
/// `rescan` (`None`: a complete, empty scan).
fn reclaim_after(
    rescan: Option<(Vec<OpaqueProcess>, bool)>,
) -> (tempfile::TempDir, PathBuf, anyhow::Result<PathBuf>) {
    let (td, p) = repo();
    let t = TurnTrack::create(&p, "turn-race", TreeClone::Copy).unwrap();
    t.release().unwrap();
    let path = t.path().to_path_buf();
    drop(t);
    testing::pretend_scans(vec![Some((vec![login(1)], false)), rescan]);
    let found = survey_ignoring(&p, Duration::ZERO, &[v(4242, "1")]).unwrap();
    assert_eq!(found.stale.len(), 1);
    assert_eq!(found.vouched, vec![login(1)]);
    let patch = p.join("salvage.patch");
    let res = reclaim_ignoring(&p, &found.stale[0], &patch, &found.vouched);
    let _ = path;
    (td, p, res)
}

/// Review on #2727: the vouched process exits between the survey and the
/// delete. The vouch named that process, so it is void; the track stays.
#[test]
fn a_vouched_pid_that_exits_before_the_delete_keeps_the_track() {
    let (_td, p, res) = reclaim_after(None);
    let err = format!("{:#}", res.unwrap_err());
    assert!(
        err.contains("pid 4242 has exited or now belongs to another process"),
        "{err}"
    );
    assert!(p.join(WORKTREES_DIR).join("turn-race").exists());
    assert!(!p.join("salvage.patch").exists());
}

/// Review on #2727: the pid is reused by a later process before the
/// delete. It is not the process the user vouched for; the track stays.
#[test]
fn a_reused_vouched_pid_keeps_the_track() {
    let (_td, p, res) = reclaim_after(Some((vec![login(2)], false)));
    let err = format!("{:#}", res.unwrap_err());
    assert!(
        err.contains("pid 4242 has exited or now belongs to another process"),
        "{err}"
    );
    assert!(p.join(WORKTREES_DIR).join("turn-race").exists());
}

/// Review on #2727: a new opaque process appearing before the delete
/// still keeps the track, vouch or not.
#[test]
fn a_new_opaque_process_before_the_delete_keeps_the_track() {
    let stranger = OpaqueProcess {
        pid: 5151,
        name: None,
        token: Some(format!("{:x}", 9)),
    };
    let (_td, p, res) = reclaim_after(Some((vec![login(1), stranger], false)));
    let err = format!("{:#}", res.unwrap_err());
    assert!(err.contains("in use by a live process"), "{err}");
    assert!(p.join(WORKTREES_DIR).join("turn-race").exists());
}

/// The same vouched process, unchanged, at the rescan: the track goes.
#[test]
fn the_same_vouched_process_at_the_rescan_lets_the_track_go() {
    let (_td, p, res) = reclaim_after(Some((vec![login(1)], false)));
    res.unwrap();
    assert!(!p.join(WORKTREES_DIR).join("turn-race").exists());
}

/// A process with no token cannot be vouched for.
#[test]
fn ignoring_a_pid_without_a_token_is_an_error() {
    let (_td, p) = repo();
    let t = TurnTrack::create(&p, "turn-nostart", TreeClone::Copy).unwrap();
    t.release().unwrap();
    testing::pretend_scan_blind(
        vec![OpaqueProcess {
            pid: 4242,
            name: None,
            token: None,
        }],
        false,
    );
    let err = survey_ignoring(&p, Duration::ZERO, &[v(4242, "1")]).unwrap_err();
    assert!(
        format!("{err:#}").contains("would not say which process it is"),
        "{err:#}"
    );
    assert!(t.path().exists());
}

/// Review on #2727: an unlisted pid is refused even with no
/// `.worktrees/` directory at all.
#[test]
fn ignoring_an_unlisted_pid_is_an_error_without_tracks_dir() {
    let (_td, p) = repo();
    testing::pretend_scan_blind(vec![login(1)], false);
    let err = survey_ignoring(&p, Duration::ZERO, &[v(9999, "1")]).unwrap_err();
    assert!(format!("{err:#}").contains("pid 9999"), "{err:#}");
    assert!(survey_ignoring(&p, Duration::ZERO, &[v(4242, "1")]).is_ok());
}

/// Review on #2727: an unlisted pid is refused when tracks exist but none
/// qualifies.
#[test]
fn ignoring_an_unlisted_pid_is_an_error_with_no_candidates() {
    let (_td, p) = repo();
    let _live = TurnTrack::create(&p, "turn-live", TreeClone::Copy).unwrap();
    testing::pretend_scan_blind(vec![login(1)], false);
    let err = survey_ignoring(&p, Duration::ZERO, &[v(9999, "1")]).unwrap_err();
    assert!(format!("{err:#}").contains("pid 9999"), "{err:#}");
}

/// Review on #2727: the reported process exits and another takes its pid
/// before the user reruns. The vouch carries the token they were shown,
/// so it is refused instead of moving onto the process they never saw.
#[test]
fn a_pid_reused_since_the_report_is_refused() {
    let (_td, p) = repo();
    let t = TurnTrack::create(&p, "turn-reused", TreeClone::Copy).unwrap();
    t.release().unwrap();
    testing::pretend_scan_blind(vec![login(2)], false);
    let err = survey_ignoring(&p, Duration::ZERO, &[v(4242, "1")]).unwrap_err();
    let err = format!("{err:#}");
    assert!(err.contains("now belongs to a different process"), "{err}");
    assert!(t.path().exists());
}

#[test]
fn a_vouch_parses_only_as_pid_and_hex_token() {
    assert_eq!(
        v(7, "AbC1"),
        Vouch {
            pid: 7,
            token: "abc1".into()
        }
    );
    assert_eq!(v(7, "abc1").to_string(), "7:abc1");
    for bad in ["7", "7:", ":ab", "x:ab", "7:zz", "7:ab:cd"] {
        assert!(bad.parse::<Vouch>().is_err(), "{bad}");
    }
}
