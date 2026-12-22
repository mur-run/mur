use super::*;
use std::io::{Read, Write};

#[test]
fn create_new_then_rename_publishes_inside_the_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("d");
    std::fs::create_dir(&dir).unwrap();
    let pinned = PinnedDir::open(&dir).unwrap();
    pinned.create_new(".t").unwrap().write_all(b"hi").unwrap();
    assert!(
        pinned.create_new(".t").is_err(),
        "an existing name is never reused"
    );
    pinned.rename(".t", "final").unwrap();
    let mut s = String::new();
    pinned
        .open_regular("final")
        .unwrap()
        .unwrap()
        .read_to_string(&mut s)
        .unwrap();
    assert_eq!(s, "hi");
}

/// The window the re-review found: the path is checked, then swapped for a
/// symlink before the write. Everything after `open` goes through the
/// descriptor, so the swap changes nothing we touch.
#[cfg(unix)]
#[test]
fn a_dir_swapped_for_a_symlink_after_open_is_not_followed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("d");
    let outside = tmp.path().join("outside");
    std::fs::create_dir(&dir).unwrap();
    std::fs::create_dir(&outside).unwrap();
    let pinned = PinnedDir::open(&dir).unwrap();

    std::fs::rename(&dir, tmp.path().join("moved")).unwrap();
    std::os::unix::fs::symlink(&outside, &dir).unwrap();

    pinned.create_new(".t").unwrap().write_all(b"x").unwrap();
    pinned.rename(".t", "final").unwrap();
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    assert!(tmp.path().join("moved").join("final").is_file());
}

#[cfg(unix)]
#[test]
fn create_new_refuses_a_planted_symlink() {
    let tmp = tempfile::tempdir().unwrap();
    let victim = tmp.path().join("victim");
    std::fs::write(&victim, "keep").unwrap();
    let dir = tmp.path().join("d");
    std::fs::create_dir(&dir).unwrap();
    std::os::unix::fs::symlink(&victim, dir.join("x")).unwrap();
    let pinned = PinnedDir::open(&dir).unwrap();
    assert!(pinned.create_new("x").is_err());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
}

#[test]
fn listing_tells_regular_files_from_directories() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("file"), "x").unwrap();
    std::fs::create_dir(tmp.path().join("sub")).unwrap();
    let pinned = PinnedDir::open(tmp.path()).unwrap();
    let mut seen = Vec::new();
    let see = |name: &str, regular| seen.push((name.to_owned(), regular));
    pinned.for_each_entry(see).unwrap();
    seen.sort();
    assert_eq!(seen, [("file".into(), true), ("sub".into(), false)]);
}
