//! Spec §5 step 2 and the §8 "Install lock" row.

use super::super::lock::lock_skill_dir;
use super::super::{LOCK_FILE, RealFs};
use super::support::*;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

/// Env var naming the skill dir the child helper locks.
const CHILD_ENV: &str = "MUR_TEST_LOCK_HOLDER_DIR";
/// Line the child prints once it holds the lock.
const CHILD_READY: &str = "MUR_TEST_LOCK_HELD";
/// How long a blocked contender is given to (wrongly) make progress.
const BLOCK_PROBE: Duration = Duration::from_millis(300);
/// Upper bound for operations that must not block.
const NO_BLOCK_TIMEOUT: Duration = Duration::from_secs(10);

fn try_lock_fresh(dir: &Path) -> bool {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join(LOCK_FILE))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&f).is_ok()
}

#[test]
fn creates_missing_skill_dir_and_lock_file() {
    let t = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(t.path().join("skills")).unwrap();
    let d = t.path().join("skills/s");
    let _l = lock_skill_dir(&RealFs, &d).unwrap();
    assert!(d.is_dir());
    assert!(d.join(LOCK_FILE).is_file());
}

#[test]
fn existing_lock_file_is_not_truncated() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(&d.join(LOCK_FILE), "prior");
    let l = lock_skill_dir(&RealFs, &d).unwrap();
    // Release first: Windows byte-range locks are mandatory and block reads
    // through a second handle. Truncation happens at open, so it is already visible.
    drop(l);
    assert_eq!(read_string(&d.join(LOCK_FILE)), "prior");
}

#[cfg(unix)]
#[test]
fn symlinked_skill_dir_is_refused_and_target_untouched() {
    let t = tempfile::tempdir().unwrap();
    let target = t.path().join("elsewhere");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::create_dir_all(t.path().join("skills")).unwrap();
    let d = t.path().join("skills/s");
    std::os::unix::fs::symlink(&target, &d).unwrap();
    assert!(lock_skill_dir(&RealFs, &d).is_err());
    assert_eq!(
        std::fs::read_dir(&target).unwrap().count(),
        0,
        "no lock file at the link target"
    );
}

#[test]
fn non_directory_skill_path_is_refused() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path().join("skills/s");
    write(&d, "a file");
    assert!(lock_skill_dir(&RealFs, &d).is_err());
}

#[test]
fn lock_path_that_is_a_directory_is_refused() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    std::fs::create_dir(d.join(LOCK_FILE)).unwrap();
    assert!(lock_skill_dir(&RealFs, &d).is_err());
}

#[cfg(unix)]
#[test]
fn lock_path_that_is_a_symlink_is_refused() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(&t.path().join("outside"), "keep");
    std::os::unix::fs::symlink(t.path().join("outside"), d.join(LOCK_FILE)).unwrap();
    assert!(lock_skill_dir(&RealFs, &d).is_err());
    assert_eq!(read_string(&t.path().join("outside")), "keep");
}

#[test]
fn second_locker_blocks_until_first_releases() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    let held = lock_skill_dir(&RealFs, &d).unwrap(); // sync point: holder has the lock
    let acquired = Arc::new(AtomicBool::new(false));
    let (a2, d2) = (acquired.clone(), d.clone());
    let contender = std::thread::spawn(move || {
        let _l = lock_skill_dir(&RealFs, &d2).unwrap();
        a2.store(true, Ordering::SeqCst);
    });
    std::thread::sleep(BLOCK_PROBE);
    assert!(
        !acquired.load(Ordering::SeqCst),
        "contender must block while the lock is held"
    );
    drop(held);
    contender.join().unwrap();
    assert!(acquired.load(Ordering::SeqCst));
}

#[test]
fn different_skills_do_not_block_each_other() {
    let t = tempfile::tempdir().unwrap();
    let a = skill_dir(&t, "a");
    let b = skill_dir(&t, "b");
    let _held = lock_skill_dir(&RealFs, &a).unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _l = lock_skill_dir(&RealFs, &b).unwrap();
        tx.send(()).unwrap();
    });
    rx.recv_timeout(NO_BLOCK_TIMEOUT)
        .expect("lock on another skill must not block");
}

#[test]
fn lock_is_released_on_drop() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    let l = lock_skill_dir(&RealFs, &d).unwrap();
    assert!(!try_lock_fresh(&d));
    drop(l);
    // A sibling test may be mid fork/exec (the kill test spawns a child), and
    // that child briefly holds a duplicate of the descriptor. The lock is
    // released as soon as it execs, so poll instead of asserting once.
    let deadline = std::time::Instant::now() + NO_BLOCK_TIMEOUT;
    while !try_lock_fresh(&d) {
        assert!(
            std::time::Instant::now() < deadline,
            "lock not released after drop"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Child half of the kill test; a no-op unless spawned by it.
#[test]
#[ignore = "child helper for lock_is_released_when_holder_process_is_killed"]
fn lock_holder_child() {
    let Ok(dir) = std::env::var(CHILD_ENV) else {
        return;
    };
    let _l = lock_skill_dir(&RealFs, Path::new(&dir)).unwrap();
    println!("{CHILD_READY}");
    std::thread::sleep(Duration::from_secs(600));
}

#[test]
fn lock_is_released_when_holder_process_is_killed() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cmd::sync_cmd::skill_bundle::tests::lock_tests::lock_holder_child",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_ENV, &d)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(
        lines.any(|l| l.map(|l| l.contains(CHILD_READY)).unwrap_or(false)),
        "child never reported holding the lock"
    );
    assert!(!try_lock_fresh(&d), "child holds the lock");
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(try_lock_fresh(&d), "a killed holder must release the lock");
}
