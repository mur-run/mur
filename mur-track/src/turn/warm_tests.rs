use super::*;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

const TRACK: &str = "turn-a";
const PLENTY: u64 = 1 << 50;

fn fake_clone(_src: &Path, dst: &Path, _plan: &CachePlan) -> anyhow::Result<CopyOutcome> {
    fs::create_dir_all(dst.join("debug/deps"))?;
    Ok(CopyOutcome::Copied {
        elapsed: Duration::from_millis(1),
    })
}

fn plenty(_: &Path) -> io::Result<u64> {
    Ok(PLENTY)
}

fn scarce(_: &Path) -> io::Result<u64> {
    Ok(0)
}

fn project() -> tempfile::TempDir {
    let tmp = tempfile::TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("target/debug/.fingerprint")).unwrap();
    tmp
}

fn lane(p: &Path) -> Lane {
    Lane {
        checkout: p.to_path_buf(),
        rel: PathBuf::new(),
        subdir: WarmBuildCacheConfig::default().turn_target_subdir,
        name: TRACK.to_string(),
    }
}

fn dst(p: &Path) -> PathBuf {
    lane(p).dir()
}

fn warm(p: &Path, cfg: &WarmBuildCacheConfig, free: FreeSpace) -> WarmOutcome {
    let track = git_track();
    warm_with(&lane(p), track.path(), cfg, free, fake_clone)
}

fn git_in(dir: &Path, args: &[&str]) {
    let st = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(st.success(), "git {args:?} failed");
}

/// A git worktree standing in for the turn track.
fn git_track() -> tempfile::TempDir {
    let t = tempfile::TempDir::new().unwrap();
    git_in(t.path(), &["init", "-q"]);
    t
}

/// An hour ago: older than any target the clone could have brought in.
fn age(path: &Path) {
    let old = std::time::SystemTime::now() - Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(old)
        .unwrap();
}

fn mtime(path: &Path) -> std::time::SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

#[test]
fn disabled() {
    let p = project();
    let cfg = WarmBuildCacheConfig {
        enabled: false,
        ..Default::default()
    };
    assert_eq!(
        warm(p.path(), &cfg, plenty),
        WarmOutcome::Skipped(SkipReason::Disabled)
    );
    assert!(!dst(p.path()).exists());
}

#[test]
fn already_warm() {
    let p = project();
    fs::create_dir_all(dst(p.path())).unwrap();
    assert_eq!(
        warm(p.path(), &Default::default(), plenty),
        WarmOutcome::AlreadyWarm
    );
}

#[test]
fn low_disk_skips_without_touching_dst() {
    let p = project();
    let out = warm(p.path(), &Default::default(), scarce);
    assert!(matches!(
        out,
        WarmOutcome::Skipped(SkipReason::LowDisk { free_gib: 0, .. })
    ));
    assert!(!dst(p.path()).exists());
}

#[test]
fn sweep_runs_before_floor() {
    let p = project();
    let orphan = p.path().join("target/turns/turn-gone");
    fs::create_dir_all(&orphan).unwrap();
    // Markerless dirs get a grace period; a dead owner does not.
    crate::turn::lane_owner::write_owner(
        &p.path().join("target/turns"),
        "turn-gone",
        &crate::turn::lane_owner::LaneOwner {
            path: p.path().join(".worktrees/turn-gone"),
            pid: 999_999_999,
        },
    )
    .unwrap();
    warm(p.path(), &Default::default(), scarce);
    assert!(
        !orphan.exists(),
        "orphan must be swept even when disk is low"
    );
}

#[test]
fn warms_into_turn_dir() {
    let p = project();
    let out = warm(p.path(), &Default::default(), plenty);
    assert!(matches!(out, WarmOutcome::Warmed { .. }));
    assert!(dst(p.path()).join("debug/deps").is_dir());
}

#[test]
fn no_source_target() {
    let p = tempfile::TempDir::new().unwrap();
    assert_eq!(
        warm(p.path(), &Default::default(), plenty),
        WarmOutcome::Skipped(SkipReason::NoSourceTarget)
    );
}

/// The bug: a source file older than the main target's build outputs was
/// treated as fresh, so the clone silently reused a stale build script.
#[test]
fn warm_bumps_track_sources_past_the_cloned_target() {
    let p = project();
    let track = git_track();
    let tracked = track.path().join("build.rs");
    let untracked = track.path().join("new.rs");
    fs::write(&tracked, "fn main() {}").unwrap();
    git_in(track.path(), &["add", "build.rs"]);
    fs::write(&untracked, "").unwrap();
    age(&tracked);
    age(&untracked);
    let before = std::time::SystemTime::now() - Duration::from_secs(60);

    let out = warm_with(
        &lane(p.path()),
        track.path(),
        &Default::default(),
        plenty,
        fake_clone,
    );

    assert!(matches!(out, WarmOutcome::Warmed { .. }));
    assert!(mtime(&tracked) > before, "tracked source left stale");
    assert!(mtime(&untracked) > before, "untracked source left stale");
}

#[test]
fn warm_skips_and_drops_clone_when_sources_cannot_be_listed() {
    let p = project();
    let not_git = tempfile::TempDir::new().unwrap();
    let out = warm_with(
        &lane(p.path()),
        not_git.path(),
        &Default::default(),
        plenty,
        fake_clone,
    );
    assert!(matches!(out, WarmOutcome::Skipped(SkipReason::Failed(_))));
    assert!(
        !dst(p.path()).exists(),
        "a clone that may be stale must not stay"
    );
}

#[test]
fn warm_drops_clone_when_track_is_not_a_work_tree_root() {
    // A track whose own registration is gone resolves to whatever repo
    // encloses it; its sources must not be listed from that repo.
    let p = project();
    let outer = git_track();
    let nested = outer.path().join("gone-track");
    fs::create_dir_all(&nested).unwrap();
    let out = warm_with(
        &lane(p.path()),
        &nested,
        &Default::default(),
        plenty,
        fake_clone,
    );
    let WarmOutcome::Skipped(SkipReason::Failed(why)) = out else {
        panic!("expected a skip, got {out:?}");
    };
    assert!(why.contains("not a git work tree root"), "{why}");
    assert!(
        !dst(p.path()).exists(),
        "a clone that may be stale must not stay"
    );
}
