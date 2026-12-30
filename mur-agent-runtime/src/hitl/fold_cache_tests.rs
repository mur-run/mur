//! The kept fold may skip work but never change an answer. Tampering with a
//! log the store has already looked into is in `store_integrity_tests`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Duration;
use mur_common::agent::HITL_CHANNEL_FILE;
use mur_common::hitl::HitlResponse;
use mur_common::identity::AgentIdentity;

use super::*;
use crate::hitl::store::{DecisionStore, Settled};

const ALLOW: Option<Settled> = Some(Settled::Allow);

fn store(home: &Path, id: &Arc<AgentIdentity>) -> ChannelDecisionStore {
    ChannelDecisionStore::new(home.to_path_buf(), "qa".into(), id.clone(), 0)
}

fn allow(hash: &str, at: DateTime<Utc>) -> HitlResponse {
    HitlResponse {
        reviewer_verdict: None,
        hitl_id: hash.into(),
        action_hash: hash.into(),
        allow: true,
        reason: String::new(),
        surface: "hub".into(),
        issued_at: Some(at),
        label: None,
    }
}

fn channel_id(home: &Path) -> String {
    std::fs::read_to_string(home.join("agents/qa").join(HITL_CHANNEL_FILE)).unwrap()
}

fn log_path(home: &Path) -> PathBuf {
    let store = mur_channel::ChannelStore::new(home);
    store.events_path(&channel_id(home)).unwrap()
}

/// Empty the kept rows, so a lookup that reuses them finds nothing in them.
fn hollow(s: &ChannelDecisionStore) {
    let mut kept = s.folded.lock().unwrap();
    kept.as_mut().expect("a fold is kept").rows = Rows::default();
}

#[tokio::test]
async fn a_lookup_folds_only_the_lines_added_since_the_last() {
    let (tmp, id) = (
        tempfile::tempdir().unwrap(),
        Arc::new(AgentIdentity::generate()),
    );
    let s = store(tmp.path(), &id);
    s.record(allow("h1", Utc::now())).await;
    assert_eq!(s.lookup("h1").await, ALLOW);
    hollow(&s);
    assert_eq!(s.lookup("h1").await, None, "line 1 was not folded again");
    s.record(allow("h2", Utc::now())).await;
    assert_eq!(s.lookup("h2").await, ALLOW, "line 2 was folded");
    assert_eq!(s.lookup("h1").await, None, "and nothing before it");
}

/// `hitl/forget` and the gate each hold a store of their own.
#[tokio::test]
async fn a_revocation_written_by_another_store_is_seen() {
    let (tmp, id) = (
        tempfile::tempdir().unwrap(),
        Arc::new(AgentIdentity::generate()),
    );
    let (gate, other) = (store(tmp.path(), &id), store(tmp.path(), &id));
    gate.record(allow("h1", Utc::now())).await;
    assert_eq!(gate.lookup("h1").await, ALLOW);
    other.forget(None).unwrap();
    assert_eq!(gate.lookup("h1").await, None);
}

/// Sealed again, so the log is trusted, but its earlier lines are not the ones
/// that were folded: with fewer lines, and with as many.
#[tokio::test]
async fn a_rewritten_log_is_folded_from_the_start() {
    for copies in [1, 2] {
        let (tmp, id) = (
            tempfile::tempdir().unwrap(),
            Arc::new(AgentIdentity::generate()),
        );
        let s = store(tmp.path(), &id);
        s.record(allow("h1", Utc::now())).await;
        s.record(allow("h2", Utc::now())).await;
        assert_eq!(s.lookup("h1").await, ALLOW);
        let log = std::fs::read_to_string(log_path(tmp.path())).unwrap();
        let second = log.split_inclusive('\n').nth(1).unwrap();
        std::fs::write(log_path(tmp.path()), second.repeat(copies)).unwrap();
        integrity::reseal_for_test(tmp.path(), "qa", &channel_id(tmp.path()), &id);
        assert_eq!(s.lookup("h1").await, None, "{copies} lines");
        assert_eq!(s.lookup("h2").await, ALLOW, "{copies} lines");
    }
}

#[tokio::test]
async fn a_clock_that_went_back_drops_the_fold() {
    let (tmp, id) = (
        tempfile::tempdir().unwrap(),
        Arc::new(AgentIdentity::generate()),
    );
    let s = store(tmp.path(), &id);
    s.record(allow("h1", Utc::now())).await;
    assert_eq!(s.lookup("h1").await, ALLOW);
    hollow(&s);
    s.folded.lock().unwrap().as_mut().unwrap().at += Duration::days(1);
    assert_eq!(s.lookup("h1").await, ALLOW, "folded from the start");
}

#[tokio::test]
async fn an_unterminated_last_line_is_not_kept() {
    use std::io::Write;
    let (tmp, id) = (
        tempfile::tempdir().unwrap(),
        Arc::new(AgentIdentity::generate()),
    );
    let s = store(tmp.path(), &id);
    s.record(allow("h1", Utc::now())).await;
    let mut log = std::fs::OpenOptions::new()
        .append(true)
        .open(log_path(tmp.path()))
        .unwrap();
    log.write_all(b"{\"torn").unwrap();
    assert_eq!(s.lookup("h1").await, ALLOW);
    assert!(s.folded.lock().unwrap().is_none());
    log.write_all(b"\n").unwrap();
    assert_eq!(s.lookup("h1").await, ALLOW);
    assert!(s.folded.lock().unwrap().is_some());
}

#[tokio::test]
async fn kept_rows_follow_the_clock() {
    let (tmp, id) = (
        tempfile::tempdir().unwrap(),
        Arc::new(AgentIdentity::generate()),
    );
    let s = store(tmp.path(), &id);
    let now = Utc::now();
    s.record(allow("now", now)).await;
    s.record(allow("in-a-day", now + Duration::days(1))).await;
    let ch = channel_id(tmp.path());
    let events = ChannelService::open(tmp.path()).unwrap().load_events(&ch);
    let mut rows = Rows::default();
    for e in &events.unwrap() {
        rows.push(&ch, e, &id.verifying_key_bytes(), now);
    }
    let mut live = |days| {
        let mut v: Vec<_> = rows.live(now + Duration::days(days)).into_keys().collect();
        v.sort();
        v.join(" ")
    };
    assert_eq!(live(0), "now");
    assert_eq!(live(1), "in-a-day now");
    assert_eq!(live(8), "in-a-day", "a week and a day later");
    assert_eq!(live(9), "");
}
