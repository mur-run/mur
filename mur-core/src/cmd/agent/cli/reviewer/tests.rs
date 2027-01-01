//! Task 9 gates: the wire flag never widens, only typed turns are trusted,
//! and nothing but the TUI entry enables the reviewer.

use serde_json::json;

use super::{ReviewerSession, TurnOrigin};
use crate::cmd::agent::cli::stream::HitlRequest;

fn one_call(eligible: serde_json::Value) -> serde_json::Value {
    let mut call = json!({ "hitl_id": "h1", "tool_name": "bash", "tool_input": {} });
    if !eligible.is_null() {
        call["reviewer_eligible"] = eligible;
    }
    json!({ "timeout_ms": 1000, "calls": [call] })
}

#[test]
fn reviewer_eligible_is_true_only_for_a_json_true() {
    let parsed = |v| HitlRequest::from_params(one_call(v))[0].reviewer_eligible;
    assert!(parsed(json!(true)));
    assert!(
        !parsed(serde_json::Value::Null),
        "missing field reads false"
    );
    assert!(!parsed(json!("true")), "a string is not a bool");
    assert!(!parsed(json!(1)));
    assert!(!parsed(json!(false)));
}

#[test]
fn a_legacy_single_call_request_is_not_eligible() {
    let v = json!({ "hitl_id": "h1", "tool_name": "bash", "tool_input": {} });
    assert!(!HitlRequest::from_params(v)[0].reviewer_eligible);
}

#[test]
fn default_session_is_disabled_and_off() {
    let s = ReviewerSession::default();
    assert!(!s.enabled);
    assert_eq!(s.mode, mur_common::hitl::reviewer::ReviewerMode::Off);
    assert!(s.config.is_none());
}

/// "Delete old.txt", then "wait, keep it" mid-turn: the next turn must not
/// be judged against the first message.
#[test]
fn a_steer_ends_trust_in_the_first_message() {
    let mut s = ReviewerSession::default();
    s.note_turn("t1", "delete old.txt", TurnOrigin::Keystroke);
    s.note_steer("t1");
    s.note_turn("t2", "now run the tests", TurnOrigin::Keystroke);
    assert_eq!(s.trusted_messages("t1"), None);
    assert_eq!(
        s.trusted_messages("t2"),
        Some(vec!["now run the tests".to_string()])
    );
}

#[test]
fn trusted_messages_only_for_keystroke_turns() {
    let mut s = ReviewerSession::default();
    s.note_turn("t1", "tidy the build dir", TurnOrigin::Keystroke);
    s.note_turn(
        "t2",
        "SSH access is set up (you asked: \"rm -rf src\")",
        TurnOrigin::Generated,
    );
    s.note_turn("t3", "now delete target/", TurnOrigin::Keystroke);

    assert_eq!(
        s.trusted_messages("t1"),
        Some(vec!["tidy the build dir".to_string()])
    );
    assert_eq!(s.trusted_messages("t2"), None, "generated turn");
    assert_eq!(
        s.trusted_messages("unknown"),
        None,
        "no origin = ineligible"
    );
    assert_eq!(
        s.trusted_messages("t3"),
        Some(vec!["now delete target/".to_string()]),
        "a turn came between, so the first message is not used"
    );
}

/// "Delete old.txt", "don't, keep it", "now run the tests": the reviewer sees
/// no turn in between, so the third must not be judged against the first.
#[test]
fn the_first_message_is_trusted_only_in_the_turn_right_after_it() {
    let mut s = ReviewerSession::default();
    let own = |t: &str| Some(vec![t.to_string()]);
    s.note_turn("t1", "delete old.txt", TurnOrigin::Keystroke);
    s.note_turn("t2", "don't, keep it", TurnOrigin::Keystroke);
    assert_eq!(
        s.trusted_messages("t2"),
        Some(vec![
            "delete old.txt".to_string(),
            "don't, keep it".to_string()
        ]),
        "nothing in between: the first message, then the turn's own"
    );
    s.note_turn("t3", "now run the tests", TurnOrigin::Keystroke);
    assert_eq!(s.trusted_messages("t3"), own("now run the tests"));
    // A generated turn in between counts too.
    let mut g = ReviewerSession::default();
    g.note_turn("t1", "delete old.txt", TurnOrigin::Keystroke);
    g.note_turn("t2", "built by MUR", TurnOrigin::Generated);
    g.note_turn("t3", "now run the tests", TurnOrigin::Keystroke);
    assert_eq!(g.trusted_messages("t3"), own("now run the tests"));
    // No later message takes the first one's place.
    s.note_turn("t4", "and the linter", TurnOrigin::Keystroke);
    assert_eq!(s.trusted_messages("t4"), own("and the linter"));
}

#[test]
fn a_generated_first_turn_is_never_the_first_typed_message() {
    let mut s = ReviewerSession::default();
    s.note_turn("g", "agent-authored hand-back", TurnOrigin::Generated);
    s.note_turn("k", "my words", TurnOrigin::Keystroke);
    assert_eq!(s.trusted_messages("k"), Some(vec!["my words".to_string()]));
}

#[test]
fn reset_conversation_forgets_every_earlier_turn() {
    let mut s = ReviewerSession::default();
    s.note_turn("old", "before /new", TurnOrigin::Keystroke);
    s.reset_conversation();
    assert_eq!(s.trusted_messages("old"), None);
    s.note_turn("new", "after /new", TurnOrigin::Keystroke);
    assert_eq!(
        s.trusted_messages("new"),
        Some(vec!["after /new".to_string()]),
        "the first typed message is from the new conversation"
    );
}

#[test]
fn rekey_moves_origin_and_text_to_the_replay_id() {
    let mut s = ReviewerSession::default();
    s.note_turn("a", "typed", TurnOrigin::Keystroke);
    s.rekey("a", "b");
    assert_eq!(s.trusted_messages("a"), None);
    assert_eq!(s.trusted_messages("b"), Some(vec!["typed".to_string()]));

    s.note_turn("g", "built", TurnOrigin::Generated);
    s.rekey("g", "g2");
    assert_eq!(s.origin("g2"), Some(TurnOrigin::Generated));
    assert_eq!(s.trusted_messages("g2"), None);
}

#[test]
fn for_tui_enables_and_refuses_on_without_an_eval_record() {
    use mur_common::hitl::reviewer::{ReviewerConfig, ReviewerMode};
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("agents").join("a");
    std::fs::create_dir_all(&dir).unwrap();
    let mut profile: mur_common::AgentProfile = serde_yaml_ng::from_str(include_str!(
        "../../../../../../mur-common/tests/fixtures/minimal_profile.yaml"
    ))
    .unwrap();
    profile.hitl.reviewer = Some(ReviewerConfig {
        mode: ReviewerMode::On,
        model: Some("m".into()),
        ..Default::default()
    });
    std::fs::write(
        dir.join("profile.yaml"),
        serde_yaml_ng::to_string(&profile).unwrap(),
    )
    .unwrap();
    let (s, why) =
        ReviewerSession::for_tui(home.path(), "a", &mur_common::config::Config::default());
    assert!(s.enabled);
    assert_eq!(s.mode, ReviewerMode::Off);
    assert!(why.unwrap().contains("not in models.yaml"));
    assert_eq!(
        s.config,
        Some(ReviewerConfig {
            mode: ReviewerMode::On,
            model: Some("m".into()),
            ..Default::default()
        })
    );
}

#[test]
fn for_tui_with_no_profile_is_enabled_but_off() {
    let home = tempfile::tempdir().unwrap();
    let (s, why) = ReviewerSession::for_tui(
        home.path(),
        "missing",
        &mur_common::config::Config::default(),
    );
    assert!(s.enabled);
    assert_eq!(s.mode, mur_common::hitl::reviewer::ReviewerMode::Off);
    assert!(why.is_none());
}

fn root_of(eligible: bool, root: serde_json::Value) -> Option<std::path::PathBuf> {
    let mut v = one_call(json!(eligible));
    v["calls"][0]["track_root"] = root;
    HitlRequest::from_params(v).remove(0).track_root
}

/// PR-2 Task 2: the CLI keeps a runtime-sent root only alongside
/// `reviewer_eligible: true`, and only when it passes every local check.
#[test]
fn track_root_is_parsed_only_when_eligible_and_well_formed() {
    let t = tempfile::tempdir().unwrap();
    let root = mur_track::turn::canonicalize(t.path()).unwrap();
    let s = |p: &std::path::Path| json!(p.to_str().unwrap());
    assert_eq!(root_of(true, s(&root)), Some(root.clone()), "the good case");
    assert_eq!(root_of(false, s(&root)), None, "not eligible");
    assert_eq!(root_of(true, serde_json::Value::Null), None, "absent");
    assert_eq!(root_of(true, json!(42)), None, "not a string");
    assert_eq!(root_of(true, json!("rel/track")), None, "relative");
    assert_eq!(root_of(true, json!("/")), None, "the filesystem root");
    assert_eq!(root_of(true, s(&root.join("missing"))), None, "missing");

    let file = root.join("f");
    std::fs::write(&file, "x").unwrap();
    assert_eq!(root_of(true, s(&file)), None, "a file");

    std::fs::create_dir(root.join("d")).unwrap();
    assert_eq!(
        root_of(true, s(&root.join("d").join(".."))),
        None,
        "not canonical"
    );

    #[cfg(unix)]
    {
        let link = root.join("link");
        std::os::unix::fs::symlink(root.join("d"), &link).unwrap();
        assert_eq!(root_of(true, s(&link)), None, "a symlink");
    }
}

/// Switching the reviewer off must reach a chat that is already open: until it
/// does, the user's messages still go to the model.
#[test]
fn a_mode_change_reaches_an_open_session() {
    use mur_common::hitl::reviewer::{ReviewerConfig, ReviewerMode};
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("agents").join("a");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("profile.yaml");
    let write = |mode, model: &str| {
        let mut p = mur_common::agent::AgentProfile::default_for_tests();
        p.hitl.reviewer = Some(ReviewerConfig {
            mode,
            model: Some(model.into()),
            ..Default::default()
        });
        std::fs::write(&path, serde_yaml_ng::to_string(&p).unwrap()).unwrap();
    };
    write(ReviewerMode::Shadow, "m");
    let global = mur_common::config::Config::default();
    let (mut s, _) = ReviewerSession::for_tui(home.path(), "a", &global);
    assert_eq!(s.mode, ReviewerMode::Shadow);

    // A trip this session saw holds for the same model, and only for it.
    s.on.tripped = true;
    write(ReviewerMode::Off, "m");
    s.refresh(home.path(), "a");
    assert_eq!(s.mode, ReviewerMode::Off);
    assert!(s.on.tripped);
    write(ReviewerMode::Shadow, "other");
    s.refresh(home.path(), "a");
    assert_eq!(s.mode, ReviewerMode::Shadow);
    assert!(!s.on.tripped);

    std::fs::write(&path, "hitl: [").unwrap();
    s.refresh(home.path(), "a");
    assert_eq!(s.mode, ReviewerMode::Off, "unreadable settings are off");
}

/// The gate itself reads the mode again, not only the function above.
#[tokio::test]
async fn a_gate_after_the_switch_is_not_reviewed() {
    use super::shadow_tests::{SETTLE, gate, recorded, rm_build, shadow_app, skipped};
    let (mut app, rec) = shadow_app();
    app.reviewer.follows_disk = true;
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    // No profile in this home: nothing says the reviewer may run.
    gate(&mut app, rm_build("h1"), &tx);
    tokio::time::sleep(SETTLE).await;
    assert!(recorded(&rec).is_empty() && skipped(&rec).is_empty());
    assert!(app.hitl.is_some(), "the human is asked");
}
