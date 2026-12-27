use std::cell::RefCell;
use std::sync::Arc;

use mur_agent_runtime::hitl::store::ChannelDecisionStore;
use mur_common::hitl::HitlResponse;
use mur_common::hitl::reviewer::{BlastRadius, Decision, ReviewerVerdict};
use mur_common::hitl::surface::{CLI_SURFACE, REVIEWER_SURFACE};
use mur_common::identity::AgentIdentity;
use tempfile::TempDir;

use super::*;

const AGENT: &str = "qa";

/// A home whose log holds one answer per `(hitl_id, surface, turn, model)`.
fn home_with(answers: &[(&str, &str, &str, &str)]) -> TempDir {
    let dir = TempDir::new().unwrap();
    let id = Arc::new(AgentIdentity::generate());
    id.save(&dir.path().join("agents").join(AGENT)).unwrap();
    let store = ChannelDecisionStore::new(dir.path().to_path_buf(), AGENT.into(), id, 0);
    for (hitl_id, surface, turn, model) in answers {
        store
            .record_checked(&HitlResponse {
                hitl_id: (*hitl_id).into(),
                action_hash: format!("hash-{hitl_id}"),
                allow: true,
                reason: String::new(),
                surface: (*surface).into(),
                issued_at: Some(chrono::Utc::now()),
                label: None,
                reviewer_verdict: Some(ReviewerVerdict {
                    model_id: (*model).into(),
                    decision: Decision::Allow,
                    reason: "user asked".into(),
                    blast_radius: BlastRadius::TurnTrack,
                    snapshot_id: None,
                    turn: Some((*turn).into()),
                    latency_ms: 1,
                }),
            })
            .unwrap();
    }
    dir
}

#[test]
fn undoing_a_turn_trips_each_model_that_released_in_it() {
    let home = home_with(&[
        ("h1", REVIEWER_SURFACE, "t1", "a"),
        ("h2", REVIEWER_SURFACE, "t1", "a"),
        ("h3", REVIEWER_SURFACE, "t1", "b"),
        ("h4", REVIEWER_SURFACE, "t2", "c"),
    ]);
    let sent = RefCell::new(Vec::new());
    let out = trip_with(home.path(), AGENT, "t1", |p| {
        sent.borrow_mut().push(p);
        Ok(())
    });
    assert_eq!(
        *sent.borrow(),
        [
            json!({"model_id": "a", "trigger": "user_undo", "hitl_id": "h2"}),
            json!({"model_id": "b", "trigger": "user_undo", "hitl_id": "h3"}),
        ]
    );
    assert_eq!(out.len(), 2);
    assert!(out[0].contains("now off"), "{out:?}");
}

#[test]
fn a_turn_the_reviewer_released_nothing_in_trips_nothing() {
    let home = home_with(&[
        ("h1", CLI_SURFACE, "t1", "a"),
        ("h2", REVIEWER_SURFACE, "t2", "a"),
    ]);
    let never = |_| -> Result<()> { panic!("must not trip") };
    assert!(trip_with(home.path(), AGENT, "t1", never).is_empty());
    let empty = TempDir::new().unwrap();
    assert!(trip_with(empty.path(), AGENT, "t1", never).is_empty());
}

#[test]
fn a_trip_that_cannot_be_recorded_says_the_reviewer_is_still_on() {
    let home = home_with(&[("h1", REVIEWER_SURFACE, "t1", "a")]);
    let out = trip_with(home.path(), AGENT, "t1", |_| anyhow::bail!("not running"));
    assert!(out[0].contains("STILL ON"), "{out:?}");
    assert!(out[0].contains("not running"), "{out:?}");
    assert!(out[0].contains("mur agent hitl qa undo h1"), "{out:?}");
}
