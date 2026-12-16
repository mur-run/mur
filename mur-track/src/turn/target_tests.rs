use super::WORKTREES_DIR;
use super::lane_owner::{LaneOwner, marker_path, write_owner};
use super::target::*;
use std::path::Path;
use std::time::Duration;

/// Not a live process on any test host.
const DEAD_PID: u32 = 999_999_999;

/// The sweep with no grace: markerless dirs are judged at once.
fn sweep_now(project: &Path) -> SweepReport {
    sweep_lane_root(
        &project.join("target/turns"),
        &project.join(WORKTREES_DIR),
        Duration::ZERO,
    )
}

fn mkdir(p: &Path) {
    std::fs::create_dir_all(p).unwrap();
}

/// A turn dir with some content, like a real target clone.
fn make_turn_dir(project: &Path, name: &str) -> std::path::PathBuf {
    let d = turn_target_dir(project, "turns", name);
    mkdir(&d.join("debug/deps"));
    std::fs::write(d.join("debug/deps/libx.rlib"), b"x").unwrap();
    d
}

#[test]
fn turn_target_dir_layout() {
    assert_eq!(
        turn_target_dir(Path::new("/p"), "turns", "turn-01ab"),
        Path::new("/p/target/turns/turn-01ab")
    );
}

#[test]
fn remove_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let d = make_turn_dir(tmp.path(), "turn-a");
    remove_turn_target(&d).unwrap();
    assert!(!d.exists());
    remove_turn_target(&d).unwrap();
}

#[test]
fn sweep_removes_orphan_keeps_live() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path();
    mkdir(&p.join(WORKTREES_DIR).join("turn-a"));
    let live = make_turn_dir(p, "turn-a");
    let orphan = make_turn_dir(p, "turn-b");

    let report = sweep_now(p);

    assert!(live.exists());
    assert!(!orphan.exists());
    assert_eq!(report.removed, vec![orphan]);
    assert!(report.failed.is_empty());
}

#[test]
fn sweep_missing_subdir_is_empty() {
    let tmp = tempfile::tempdir().unwrap();
    let report = sweep_now(tmp.path());
    assert!(report.removed.is_empty());
    assert!(report.failed.is_empty());
}

#[test]
fn sweep_and_remove_race() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().to_path_buf();
    let d = make_turn_dir(&p, "turn-race");
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let (p, d) = (p.clone(), d.clone());
            std::thread::spawn(move || {
                if i % 2 == 0 {
                    remove_turn_target(&d).unwrap();
                } else {
                    let r = sweep_now(&p);
                    assert!(r.failed.is_empty(), "{:?}", r.failed);
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert!(!d.exists());
}

#[test]
fn sweep_clears_stale_trash() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path();
    let trash = p.join("target/turns/.trash-turn-x-1-2");
    mkdir(&trash.join("debug"));

    let report = sweep_now(p);

    assert!(!trash.exists());
    assert!(report.removed.is_empty(), "trash is not a turn dir");
}

#[test]
fn sweep_keeps_scratch_of_live_turn_removes_orphan_scratch() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path();
    mkdir(&p.join(WORKTREES_DIR).join("turn-a"));
    // A warm-cache clone still in flight for a live turn.
    let live_scratch = make_turn_dir(p, "turn-a.tmp-4242");
    // Left behind by a crashed clone whose turn is gone.
    let orphan_scratch = make_turn_dir(p, "turn-b.tmp-4242");

    let report = sweep_now(p);

    assert!(live_scratch.exists());
    assert!(!orphan_scratch.exists());
    assert_eq!(report.removed, vec![orphan_scratch]);
    assert!(report.failed.is_empty());
}

#[test]
fn sweep_judges_non_pid_suffix_by_full_name() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path();
    mkdir(&p.join(WORKTREES_DIR).join("turn-a"));
    // Not a scratch dir: the suffix after `.tmp-` is not a pid.
    let odd = make_turn_dir(p, "turn-a.tmp-x");

    sweep_now(p);

    assert!(!odd.exists());
}

#[test]
fn markerless_young_dir_survives_the_default_grace() {
    let tmp = tempfile::tempdir().unwrap();
    let young = make_turn_dir(tmp.path(), "turn-new");
    let report = sweep_orphan_turn_targets(tmp.path(), "turns");
    assert!(
        young.exists(),
        "a markerless dir younger than the grace stays"
    );
    assert!(report.removed.is_empty());
}

fn mark(project: &Path, name: &str, owner_path: &Path, pid: u32) {
    let owner = LaneOwner {
        path: owner_path.to_path_buf(),
        pid,
    };
    write_owner(&project.join("target/turns"), name, &owner).unwrap();
}

/// Rule 2's hazard: the main checkout holds a lane owned by a track under a
/// different worktree. Its live owner pid keeps it.
#[test]
fn live_owner_pid_keeps_another_worktrees_lane() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path();
    let lane = make_turn_dir(p, "turn-elsewhere");
    mark(p, "turn-elsewhere", &p.join("gone"), std::process::id());
    assert!(sweep_now(p).removed.is_empty());
    assert!(lane.exists());
}

#[test]
fn existing_owner_path_keeps_the_lane_after_its_pid_died() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path();
    let wt = p.join("some-worktree");
    mkdir(&wt);
    let lane = make_turn_dir(p, "wt");
    mark(p, "wt", &wt, DEAD_PID);
    sweep_now(p);
    assert!(lane.exists(), "a restart must not drop a worktree's cache");
}

#[test]
fn dead_pid_and_missing_path_is_swept_with_its_marker() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path();
    let lane = make_turn_dir(p, "turn-dead");
    mark(p, "turn-dead", &p.join("gone"), DEAD_PID);
    let report = sweep_now(p);
    assert_eq!(report.removed, vec![lane.clone()]);
    assert!(!lane.exists());
    assert!(!marker_path(&p.join("target/turns"), "turn-dead").exists());
}

#[test]
fn a_marker_overrides_worktree_presence() {
    // The worktree dir exists under this project, but the marker says the
    // owner is dead and its recorded path is gone: the marker decides.
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path();
    mkdir(&p.join(WORKTREES_DIR).join("turn-x"));
    let lane = make_turn_dir(p, "turn-x");
    mark(p, "turn-x", &p.join("moved-away"), DEAD_PID);
    sweep_now(p);
    assert!(!lane.exists());
}

#[test]
fn the_owners_dir_is_never_treated_as_a_lane() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path();
    mark(p, "turn-live", &p.join("x"), std::process::id());
    let report = sweep_now(p);
    assert!(report.removed.is_empty());
    assert!(p.join("target/turns/.owners").is_dir());
}

#[test]
fn remove_drops_the_marker() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path();
    let lane = make_turn_dir(p, "turn-a");
    mark(p, "turn-a", &p.join("x"), std::process::id());
    remove_turn_target(&lane).unwrap();
    assert!(!marker_path(&p.join("target/turns"), "turn-a").exists());
}
