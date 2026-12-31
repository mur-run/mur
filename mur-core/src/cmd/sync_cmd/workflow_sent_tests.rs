use super::*;
use crate::cmd::sync_cmd::workflow_base::{base_sha256, mark_synced};

fn sha(content: &str) -> String {
    sha256_hex(content.as_bytes())
}

fn record(dir: &Path, content: &str) {
    Sent::read(dir, "demo")
        .with(content)
        .save(dir, "demo")
        .unwrap();
}

fn uploads(dir: &Path) -> Vec<String> {
    Sent::read(dir, "demo").uploads
}

#[test]
fn a_sync_ends_the_record() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for content in ["a", "b", "a"] {
        record(dir, content);
    }
    assert_eq!(uploads(dir), [sha("b"), sha("a")]);
    mark_synced(dir, "demo", "a").unwrap();
    assert!(uploads(dir).is_empty());
    assert!(!sent_path(dir, "demo").exists());
}

/// An older MUR rewrites `.synced` alone.
#[test]
fn a_record_from_before_an_older_mur_synced_does_not_count() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    mark_synced(dir, "demo", "v1").unwrap();
    record(dir, "b");
    std::fs::write(synced_path(dir, "demo"), "other").unwrap();
    assert!(uploads(dir).is_empty());
    assert!(!adopt(dir, "demo", "b").unwrap());
}

/// An older MUR, which takes no lock, pulls a version during a push.
#[test]
fn what_a_push_saves_after_a_sync_by_another_process_does_not_count() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    mark_synced(dir, "demo", "v1").unwrap();
    record(dir, "b");
    let push = Sent::read(dir, "demo");
    mark_synced(dir, "demo", "a").unwrap();
    for late in [push.with("c"), push] {
        late.save(dir, "demo").unwrap();
        assert!(uploads(dir).is_empty());
        assert!(!adopt(dir, "demo", "b").unwrap());
        assert!(!adopt(dir, "demo", "c").unwrap());
    }
}

/// Otherwise the record would count again once `.synced` is back at `v1`.
#[test]
fn the_markers_stay_if_the_record_cannot_be_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    mark_synced(dir, "demo", "v1").unwrap();
    std::fs::create_dir(sent_path(dir, "demo")).unwrap();
    assert!(mark_synced(dir, "demo", "v2").is_err());
    assert_eq!(base_sha256(dir, "demo"), sha("v1"));
}

/// Without the marker, the next pull would not know the upload as its own.
#[test]
fn an_adopted_upload_is_the_base_even_if_the_record_cannot_be_written() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    mark_synced(dir, "demo", "v1").unwrap();
    record(dir, "a");
    record(dir, "b");
    let path = sent_path(dir, "demo");
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&path, permissions).unwrap();
    assert!(adopt(dir, "demo", "a").unwrap());
    assert_eq!(base_sha256(dir, "demo"), sha("a"));
    assert!(uploads(dir).is_empty());
}

#[test]
fn the_oldest_uploads_are_dropped() {
    let tmp = tempfile::tempdir().unwrap();
    for n in 0..=MAX_SENT {
        record(tmp.path(), &n.to_string());
    }
    let all = uploads(tmp.path());
    assert_eq!(all.len(), MAX_SENT);
    assert_eq!(all[0], sha("1"));
}

#[test]
fn a_base_is_not_tried_twice() {
    let tmp = tempfile::tempdir().unwrap();
    for content in ["a", "b", "c", "d"] {
        record(tmp.path(), content);
    }
    let sent = Sent::read(tmp.path(), "demo");
    assert_eq!(sent.other_bases(&sha("b"), "d"), [sha("c"), sha("a")]);
}

#[test]
fn adopting_one_upload_keeps_the_others() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    record(dir, "a");
    record(dir, "b");
    assert!(!adopt(dir, "demo", "c").unwrap());
    assert!(adopt(dir, "demo", "a").unwrap());
    assert_eq!(base_sha256(dir, "demo"), sha("a"));
    assert_eq!(uploads(dir), [sha("b")]);
}
