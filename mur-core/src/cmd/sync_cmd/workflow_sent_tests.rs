use super::*;
use crate::cmd::sync_cmd::workflow_base::{base_sha256, mark_synced};

fn sha(content: &str) -> String {
    sha256_hex(content.as_bytes())
}

#[test]
fn a_sync_ends_the_record() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    record(dir, "demo", "a");
    record(dir, "demo", "b");
    record(dir, "demo", "a");
    assert_eq!(sent(dir, "demo"), [sha("b"), sha("a")]);
    mark_synced(dir, "demo", "a").unwrap();
    assert!(sent(dir, "demo").is_empty());
    assert!(!sent_path(dir, "demo").exists());
}

/// An older MUR rewrites `.synced` alone.
#[test]
fn a_record_from_before_an_older_mur_synced_does_not_count() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    mark_synced(dir, "demo", "v1").unwrap();
    record(dir, "demo", "b");
    std::fs::write(synced_path(dir, "demo"), "other").unwrap();
    assert!(sent(dir, "demo").is_empty());
    assert!(!adopt(dir, "demo", "b").unwrap());
}

#[test]
fn the_oldest_uploads_are_dropped() {
    let tmp = tempfile::tempdir().unwrap();
    for n in 0..=MAX_SENT {
        record(tmp.path(), "demo", &n.to_string());
    }
    let all = sent(tmp.path(), "demo");
    assert_eq!(all.len(), MAX_SENT);
    assert_eq!(all[0], sha("1"));
}

#[test]
fn adopting_one_upload_keeps_the_others() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    record(dir, "demo", "a");
    record(dir, "demo", "b");
    assert!(!adopt(dir, "demo", "c").unwrap());
    assert!(adopt(dir, "demo", "a").unwrap());
    assert_eq!(base_sha256(dir, "demo"), sha("a"));
    assert_eq!(sent(dir, "demo"), [sha("b")]);
}
