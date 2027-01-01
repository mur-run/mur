use std::cell::RefCell;

use mur_common::hitl::HitlResponse;
use mur_common::hitl::reviewer::{BlastRadius, Decision, ReviewerVerdict};
use mur_common::hitl::surface::{CLI_SURFACE, REVIEWER_SURFACE};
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
                    track: None,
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
    let out = trip_with(home.path(), AGENT, "t1", |model, id| {
        sent.borrow_mut().push(format!("{model} {id}"));
        Ok(())
    });
    assert_eq!(*sent.borrow(), ["a h2", "b h3"]);
    assert_eq!(out.len(), 2);
    assert!(out[0].contains("now off"), "{out:?}");
}

#[test]
fn a_turn_the_reviewer_released_nothing_in_trips_nothing() {
    let home = home_with(&[
        ("h1", CLI_SURFACE, "t1", "a"),
        ("h2", REVIEWER_SURFACE, "t2", "a"),
    ]);
    let never = |_: &str, _: &str| -> Result<()> { panic!("must not trip") };
    assert!(trip_with(home.path(), AGENT, "t1", never).is_empty());
    let empty = TempDir::new().unwrap();
    assert!(trip_with(empty.path(), AGENT, "t1", never).is_empty());
}

#[test]
fn a_trip_that_cannot_be_recorded_says_the_reviewer_is_still_on() {
    let home = home_with(&[("h1", REVIEWER_SURFACE, "t1", "a")]);
    let out = trip_with(home.path(), AGENT, "t1", |_, _| {
        anyhow::bail!("not running")
    });
    assert!(out[0].contains("STILL ON"), "{out:?}");
    assert!(out[0].contains("not running"), "{out:?}");
    assert!(out[0].contains("mur agent hitl qa undo h1"), "{out:?}");
}

fn tripped(home: &TempDir, model: &str) -> bool {
    let id = AgentIdentity::load(&home.path().join("agents").join(AGENT)).unwrap();
    ChannelDecisionStore::new(home.path().to_path_buf(), AGENT.into(), Arc::new(id), 0)
        .reviewer_tripped(model)
        .unwrap()
}

#[test]
fn a_stopped_agents_reviewer_is_switched_off_without_starting_it() {
    let home = home_with(&[("h1", REVIEWER_SURFACE, "t1", "a")]);
    let out = trip_for_undone_turn(home.path(), AGENT, "t1");
    assert!(out[0].contains("now off"), "{out:?}");
    assert!(tripped(&home, "a"));
    let dir = home.path().join("agents").join(AGENT);
    assert!(
        matches!(probe_sentinel(&dir), SentinelProbe::Free(_)),
        "the agent can start again"
    );
}

/// The log belongs to whoever holds the sentinel.
#[test]
fn a_log_someone_else_owns_is_not_written_directly() {
    let home = home_with(&[("h1", REVIEWER_SURFACE, "t1", "a")]);
    let held = probe_sentinel(&home.path().join("agents").join(AGENT));
    assert!(matches!(held, SentinelProbe::Free(_)));
    let out = trip_for_undone_turn(home.path(), AGENT, "t1");
    assert!(out[0].contains("STILL ON"), "{out:?}");
    assert!(!tripped(&home, "a"));
}

/// Status must not call the reviewer available when a release check would not.
#[test]
fn status_reads_a_lost_log_as_tripped() {
    let home = home_with(&[("h1", REVIEWER_SURFACE, "t1", "a")]);
    let dir = home.path().join("agents").join(AGENT);
    configure(&home, Some(with_model(ReviewerMode::Off, "a")));
    let said = status(home.path(), AGENT).unwrap();
    assert!(said.contains("breaker: not tripped"), "{said}");
    std::fs::remove_file(dir.join(mur_common::agent::HITL_CHANNEL_FILE)).unwrap();
    let said = status(home.path(), AGENT).unwrap();
    assert!(said.contains("breaker: counts as TRIPPED"), "{said}");
    assert!(said.contains("is missing"), "{said}");
}

fn configure(home: &TempDir, reviewer: Option<ReviewerConfig>) {
    let dir = home.path().join("agents").join(AGENT);
    std::fs::create_dir_all(&dir).unwrap();
    let mut p = mur_common::agent::AgentProfile::default_for_tests();
    p.hitl.reviewer = reviewer;
    let yaml = serde_yaml_ng::to_string(&p).unwrap();
    std::fs::write(dir.join("profile.yaml"), yaml).unwrap();
}

fn with_model(mode: ReviewerMode, model: &str) -> ReviewerConfig {
    ReviewerConfig {
        mode,
        model: Some(model.into()),
        ..Default::default()
    }
}

#[test]
fn a_mode_that_would_not_run_is_refused_and_nothing_is_written() {
    let home = TempDir::new().unwrap();
    configure(&home, None);
    for mode in [ReviewerMode::Shadow, ReviewerMode::On] {
        assert!(set_reviewer_mode(home.path(), AGENT, mode).is_err());
    }
    assert!(configured(home.path(), AGENT).unwrap().is_none());

    configure(&home, Some(with_model(ReviewerMode::Shadow, "m")));
    assert!(set_reviewer_mode(home.path(), AGENT, ReviewerMode::On).is_err());
    let o = reviewer_overview(home.path(), AGENT).unwrap();
    assert_eq!(o.configured, ReviewerMode::Shadow);
    assert_eq!(o.in_force, ReviewerMode::Shadow);
    assert!(o.shadow_blocked.is_none());
    assert!(o.on_blocked.is_some(), "no eval record yet");
    assert!(o.trip.is_none() && o.log_error.is_none() && o.releases.is_empty());
}

#[test]
fn switching_keeps_an_inherited_global_block() {
    let home = TempDir::new().unwrap();
    configure(&home, None);
    std::fs::write(
        home.path().join("config.yaml"),
        "hitl:\n  reviewer:\n    mode: off\n    model: g\n    breaker_failures: 7\n",
    )
    .unwrap();
    assert!(reviewer_overview(home.path(), AGENT).unwrap().inherited);
    set_reviewer_mode(home.path(), AGENT, ReviewerMode::Shadow).unwrap();
    assert!(!reviewer_overview(home.path(), AGENT).unwrap().inherited);
    let (_, p) = load_profile_at(home.path(), AGENT).unwrap();
    let cfg = p.hitl.reviewer.unwrap();
    assert_eq!(cfg.mode, ReviewerMode::Shadow);
    assert_eq!(cfg.model.as_deref(), Some("g"));
    assert_eq!(cfg.breaker_failures, Some(7));
    set_reviewer_mode(home.path(), AGENT, ReviewerMode::Off).unwrap();
    let o = reviewer_overview(home.path(), AGENT).unwrap();
    assert_eq!(o.in_force, ReviewerMode::Off);
}

#[test]
fn the_overview_shows_releases_and_the_trip() {
    let home = home_with(&[("h1", REVIEWER_SURFACE, "t1", "a")]);
    configure(&home, Some(with_model(ReviewerMode::Shadow, "a")));
    let o = reviewer_overview(home.path(), AGENT).unwrap();
    assert!(o.trip.is_none());
    assert_eq!(o.releases.len(), 1);
    assert_eq!(
        o.releases[0].undo.as_deref(),
        Some("mur agent hitl qa undo h1")
    );
    assert!(!o.releases[0].turn_undo_only);
    configure(&home, Some(with_model(ReviewerMode::Shadow, "a\u{202e}")));
    let o = reviewer_overview(home.path(), AGENT).unwrap();
    assert_eq!(o.model.as_deref(), Some("a\\u{202e}"));
    configure(&home, Some(with_model(ReviewerMode::Shadow, "a")));
    trip_for_undone_turn(home.path(), AGENT, "t1");
    let o = reviewer_overview(home.path(), AGENT).unwrap();
    assert_eq!(o.trip.unwrap().trigger, BreakerTrigger::UserUndo);
}

/// Once the turn is over the row's own undo no longer works, and asking for it
/// would still stop the reviewer: the Hub decides on this field.
#[test]
fn a_release_in_an_ended_turn_offers_only_the_turn_undo() {
    let home = home_with(&[("h1", REVIEWER_SURFACE, "t1", "a\u{202e}")]);
    configure(&home, Some(with_model(ReviewerMode::Shadow, "a")));
    let (root, track) = (home.path().join("proj"), home.path().join("track"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&track).unwrap();
    mur_track::UndoStore::new(&home.path().join("agents").join(AGENT))
        .snapshot("t1", &root, &track, &[])
        .unwrap();
    let o = reviewer_overview(home.path(), AGENT).unwrap();
    assert!(o.releases[0].turn_undo_only);
    assert_eq!(o.releases[0].model.as_deref(), Some("a\\u{202e}"));

    let err = undo_open_release(home.path(), AGENT, "h1").unwrap_err();
    assert!(
        err.to_string().contains("mur agent turn undo qa t1"),
        "{err}"
    );
    assert!(!tripped(&home, "a\u{202e}"));
}

/// The Hub must still be able to switch the mode, and must not read the lost
/// log as "nothing released".
#[test]
fn the_overview_reports_a_lost_log_instead_of_failing() {
    let home = home_with(&[("h1", REVIEWER_SURFACE, "t1", "a")]);
    configure(&home, Some(with_model(ReviewerMode::Shadow, "a")));
    let dir = home.path().join("agents").join(AGENT);
    std::fs::remove_file(dir.join(mur_common::agent::HITL_CHANNEL_FILE)).unwrap();
    let o = reviewer_overview(home.path(), AGENT).unwrap();
    assert_eq!(o.configured, ReviewerMode::Shadow);
    assert!(o.log_error.unwrap().contains("is missing"));
}

/// Dropping the row silently would show "nothing so far" for a real release.
#[test]
fn a_release_this_version_cannot_read_is_counted() {
    let home = home_with(&[("h1", REVIEWER_SURFACE, "t1", "a")]);
    configure(&home, Some(with_model(ReviewerMode::Shadow, "a")));
    let dir = home.path().join("agents").join(AGENT);
    let id = std::fs::read_to_string(dir.join(mur_common::agent::HITL_CHANNEL_FILE)).unwrap();
    let identity = AgentIdentity::load(&dir).unwrap();
    let svc = mur_channel::ChannelService::open(home.path()).unwrap();
    for surface in [REVIEWER_SURFACE, CLI_SURFACE] {
        svc.append_signed(
            id.trim(),
            &identity,
            0,
            mur_common::channel::ChannelActor::Agent { id: AGENT.into() },
            mur_common::channel::EventKind::HitlResponse,
            json!({ "hitl_id": "h2", "surface": surface }),
            None,
        )
        .unwrap();
    }
    let o = reviewer_overview(home.path(), AGENT).unwrap();
    assert_eq!(o.releases.len(), 1);
    assert_eq!(o.releases[0].model.as_deref(), Some("a"));
    assert_eq!(
        o.unreadable_releases, 1,
        "the reviewer's only, not the CLI's"
    );
}

#[test]
fn a_broken_global_config_is_an_error_only_for_an_agent_that_inherits_it() {
    let home = TempDir::new().unwrap();
    std::fs::write(home.path().join("config.yaml"), "hitl: [").unwrap();
    configure(&home, None);
    assert!(reviewer_overview(home.path(), AGENT).is_err());
    assert!(set_reviewer_mode(home.path(), AGENT, ReviewerMode::Off).is_err());
    let (_, p) = load_profile_at(home.path(), AGENT).unwrap();
    assert!(p.hitl.reviewer.is_none(), "no defaults were saved");

    configure(&home, Some(with_model(ReviewerMode::Shadow, "m")));
    set_reviewer_mode(home.path(), AGENT, ReviewerMode::Off).unwrap();
}

#[test]
fn a_switch_keeps_an_edit_made_while_it_waited_for_the_lock() {
    /// Long enough for the switch to reach the lock.
    const REACH_LOCK: std::time::Duration = std::time::Duration::from_millis(300);
    let home = TempDir::new().unwrap();
    configure(&home, Some(with_model(ReviewerMode::Shadow, "m")));
    let (path, mut p) = load_profile_at(home.path(), AGENT).unwrap();
    let held = crate::store::entitlements_pin::lock_for_profile(&path)
        .unwrap()
        .expect("an installed agent has a lock");
    std::thread::scope(|s| {
        let switch = s.spawn(|| set_reviewer_mode(home.path(), AGENT, ReviewerMode::Off));
        std::thread::sleep(REACH_LOCK);
        p.hitl.reviewer = Some(with_model(ReviewerMode::Shadow, "newer"));
        p.display_name = "edited".into();
        save_profile_pinned_held(&path, &mut p, &held).unwrap();
        drop(held);
        switch.join().unwrap().unwrap();
    });
    let (_, p) = load_profile_at(home.path(), AGENT).unwrap();
    assert_eq!(p.display_name, "edited");
    let cfg = p.hitl.reviewer.unwrap();
    assert_eq!(cfg.mode, ReviewerMode::Off);
    assert_eq!(cfg.model.as_deref(), Some("newer"));
}
