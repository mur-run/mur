//! `mode: on` and the breaker, CLI half (spec §3, §5.1a, §8). No agent runs
//! here, so a release the CLI offers fails to dial and falls to the human.

use std::time::Duration;

use mur_common::hitl::reviewer::ReviewerMode;
use tokio::sync::mpsc;

use super::on::{ReviewOutcome, note_result, start};
use super::shadow_tests::{
    ALLOW, Capture, SETTLE, Stub, TASK, gate, recorded, rm_build, shadow_app, skipped,
};
use super::{TurnOrigin, on};
use crate::cmd::agent::cli::app::App;
use crate::cmd::agent::cli::stream::StreamMsg;
use crate::cmd::agent::cli::{decide_hitl, handle_stream};
use std::sync::Arc;

const PROJECT: &str =
    r#"{"decision":"allow","matches_user_request":true,"blast_radius":"project","reason":"wide"}"#;
const MISMATCH: &str = r#"{"decision":"ask","matches_user_request":false,"blast_radius":"turn_track","reason":"not asked"}"#;

fn on_app(reply: &'static str) -> App {
    let (mut app, _) = shadow_app();
    app.reviewer.mode = ReviewerMode::On;
    lock(&app, mur_common::build::HITL_RELEASE_MIN_PROTO);
    app.reviewer.shadow.seams.model = Some(Arc::new(Stub::Reply(reply)));
    app
}

/// A lock file for the attached agent at `proto`, naming a socket nobody serves.
fn lock(app: &App, proto: u32) {
    let dir = app.home.join("agents").join(&app.agent);
    std::fs::create_dir_all(&dir).unwrap();
    let v = serde_json::json!({
        "schema": 1, "uuid": "u", "name": app.agent, "pid": 1, "ppid": 1,
        "started_at": "t", "binary_version": "test", "proto_version": proto,
        "transports": { "stdio": false, "unix_socket": dir.join("none.sock") },
        "card_digest": "d", "capabilities": [],
    });
    std::fs::write(dir.join("running.lock"), v.to_string()).unwrap();
}

/// Gate `h1` and return the review's outcome, leaving it unhandled.
async fn outcome(app: &mut App) -> (StreamMsg, ReviewOutcome) {
    let (tx, mut rx) = mpsc::channel(16);
    gate(app, rm_build("h1"), &tx);
    assert!(app.hitl.is_none(), "no panel while the reviewer looks");
    assert_eq!(app.reviewer.on.pending, 1);
    let msg = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let StreamMsg::Reviewed { outcome, .. } = &msg else {
        panic!("{msg:?}");
    };
    let o = outcome.clone();
    (msg, o)
}

fn trips(app: &App) -> bool {
    app.reviewer.on.tripped
}

/// Whatever is not an accepted release opens the panel: an ask, an allow with
/// a wider blast radius, an unusable reply, and an allow the runtime refused.
#[tokio::test]
async fn everything_but_an_accepted_release_reaches_the_human() {
    for reply in [MISMATCH, PROJECT, "sure", ALLOW] {
        let mut app = on_app(reply);
        let (msg, o) = outcome(&mut app).await;
        assert_ne!(o, ReviewOutcome::Released, "{reply}");
        let (tx, _rx) = mpsc::channel(16);
        handle_stream(&mut app, msg, &tx);
        assert_eq!(app.reviewer.on.pending, 0);
        let open = app.hitl.as_ref().map(|r| r.hitl_id.as_str());
        assert_eq!(open, Some("h1"), "{reply}");
        assert!(!trips(&app), "one result never trips");
    }
}

/// An allow for a path the user never wrote is not offered to the runtime:
/// the human sees the check's reason, not a failed release.
#[tokio::test]
async fn an_allow_for_an_unnamed_path_goes_to_the_human() {
    let mut app = on_app(ALLOW);
    // The fixture's first message names the path and would stay trusted.
    app.reviewer.reset_conversation();
    app.reviewer
        .note_turn(TASK, "delete the build output", TurnOrigin::Keystroke);
    let (_, o) = outcome(&mut app).await;
    let why = Some(mur_common::hitl::reviewer::named::UNNAMED_PATH_REASON.to_string());
    assert_eq!(
        o,
        ReviewOutcome::Human {
            why,
            mismatch: false
        }
    );
}

#[tokio::test]
async fn a_release_opens_no_panel_and_names_its_undo() {
    let mut app = on_app(ALLOW);
    let (tx, _rx) = mpsc::channel(16);
    app.reviewer.on.pending = 1;
    handle_stream(
        &mut app,
        StreamMsg::Reviewed {
            task_id: TASK.into(),
            req: Box::new(rm_build("h1")),
            model: "reviewer-m".into(),
            outcome: ReviewOutcome::Released,
        },
        &tx,
    );
    assert!(app.hitl.is_none());
    let undo = format!("undo: mur agent hitl {} undo h1", app.agent);
    let shown = |app: &App| app.messages.iter().any(|m| m.text.contains(&undo));
    assert!(!shown(&app), "accepted is not in force: no undo exists yet");
    handle_stream(
        &mut app,
        StreamMsg::ReviewerReleased {
            task_id: TASK.into(),
            hitl_id: "h1".into(),
            label: "rm -rf build".into(),
        },
        &tx,
    );
    assert!(shown(&app));
}

fn steer(app: &mut App, tx: &mpsc::Sender<StreamMsg>) {
    let msg = "wait, keep it";
    crate::cmd::agent::cli::turn::steer_now(app, TASK.into(), msg.into(), msg, tx);
}

/// The reviewer never sees what the user types into a running turn, so after
/// "wait, keep it" the rest of that turn is the human's.
#[tokio::test]
async fn typing_into_a_turn_ends_reviews_for_that_turn() {
    let mut app = on_app(ALLOW);
    let (tx, _rx) = mpsc::channel(16);
    steer(&mut app, &tx);
    assert!(!start(&mut app, TASK, &rm_build("h1"), &tx));
    // A retry of the same turn does not forget it; the next turn is reviewed.
    app.reviewer.rekey(TASK, "again");
    assert!(!start(&mut app, "again", &rm_build("h2"), &tx));
    app.reviewer
        .note_turn("next", "delete build", TurnOrigin::Keystroke);
    assert!(start(&mut app, "next", &rm_build("h3"), &tx));
}

/// Same, when the review was already running: its allow is not offered.
#[tokio::test]
async fn typing_while_a_review_runs_voids_its_allow() {
    let mut app = on_app(ALLOW);
    let (tx, mut rx) = mpsc::channel(16);
    gate(&mut app, rm_build("h1"), &tx);
    assert_eq!(app.reviewer.on.pending, 1);
    steer(&mut app, &tx);
    let got = loop {
        let msg = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        if let StreamMsg::Reviewed { outcome, .. } = msg {
            break outcome;
        }
    };
    let ReviewOutcome::Human { why, mismatch } = &got else {
        panic!("{got:?}");
    };
    assert!(!mismatch);
    assert!(why.as_ref().is_some_and(|w| w.contains("typed")), "{why:?}");
}

/// Merge gate §5.1a: none of these makes a model call.
#[tokio::test]
async fn calls_that_are_not_the_reviewers_make_no_model_call() {
    type Edit = fn(&mut App, &mut crate::cmd::agent::cli::stream::HitlRequest);
    let cases: [(&str, bool, Edit); 7] = [
        // The control: unedited, the model IS asked, so a `false` below is
        // the edit's doing and not a broken fixture.
        ("control", true, |_, _| {}),
        ("plain or piped", false, |a, _| a.reviewer.enabled = false),
        ("hard ask", false, |_, r| r.reviewer_eligible = false),
        ("no root", false, |_, r| r.track_root = None),
        ("hand-back turn", false, |a, _| {
            a.reviewer.note_turn(TASK, "x", TurnOrigin::Generated)
        }),
        ("tripped", false, |a, _| a.reviewer.on.tripped = true),
        ("old runtime", false, |a, _| {
            lock(a, mur_common::build::HITL_RELEASE_MIN_PROTO - 1)
        }),
    ];
    for (why, asked, edit) in cases {
        let mut app = on_app(ALLOW);
        let cap = Arc::new(Capture::default());
        app.reviewer.shadow.seams.model = Some(cap.clone());
        let mut req = rm_build("h1");
        edit(&mut app, &mut req);
        let (tx, _rx) = mpsc::channel(16);
        assert_eq!(start(&mut app, TASK, &req, &tx), asked, "{why}");
        tokio::time::sleep(SETTLE).await;
        assert_eq!(cap.0.lock().unwrap().len(), usize::from(asked), "{why}");
    }
}

#[tokio::test]
async fn only_failures_in_a_row_trip() {
    let mut app = on_app(ALLOW);
    for failed in [true, true, false, true, true, false, false, false] {
        note_result(&mut app, "reviewer-m", failed);
        assert!(!trips(&app));
    }
    for _ in 0..3 {
        note_result(&mut app, "reviewer-m", true);
    }
    assert!(trips(&app));
}

#[tokio::test]
async fn denying_a_mismatch_trips_and_denying_anything_else_does_not() {
    for (reply, want) in [(MISMATCH, true), (PROJECT, false)] {
        let mut app = on_app(reply);
        let (msg, _) = outcome(&mut app).await;
        let (tx, _rx) = mpsc::channel(16);
        handle_stream(&mut app, msg, &tx);
        decide_hitl(&mut app, &tx, false);
        assert_eq!(trips(&app), want, "{reply}");
    }
}

/// Shadow: denying a would-be allow trips, whichever lands first, and a
/// tripped reviewer records a skip instead of calling the model.
#[tokio::test]
async fn shadow_trips_on_a_would_be_release_the_human_denied() {
    for deny_first in [false, true] {
        let (mut app, rec) = shadow_app();
        let (tx, _rx) = mpsc::channel(16);
        gate(&mut app, rm_build("h1"), &tx);
        if !deny_first {
            tokio::time::sleep(SETTLE).await;
        }
        decide_hitl(&mut app, &tx, false);
        tokio::time::sleep(SETTLE).await;
        gate(&mut app, rm_build("h2"), &tx);
        tokio::time::sleep(SETTLE).await;
        assert!(trips(&app), "deny_first={deny_first}");
        assert_eq!(recorded(&rec).len(), 1, "h2 was not judged");
        assert_eq!(skipped(&rec)[0]["reason"], "breaker_tripped");
    }
}

#[tokio::test]
async fn approving_what_shadow_would_allow_does_not_trip() {
    let (mut app, _rec) = shadow_app();
    let (tx, _rx) = mpsc::channel(16);
    gate(&mut app, rm_build("h1"), &tx);
    tokio::time::sleep(SETTLE).await;
    decide_hitl(&mut app, &tx, true);
    on::settle_shadow(&mut app);
    assert!(!trips(&app));
}

/// The settings can change while a review runs. What the old model did must
/// not be held against the new one.
#[tokio::test]
async fn a_late_result_is_not_counted_against_another_model() {
    let use_model = |app: &mut App, m: &str| {
        app.reviewer.config.as_mut().unwrap().model = Some(m.into());
    };
    let mut app = on_app(MISMATCH);
    let (msg, _) = outcome(&mut app).await;
    use_model(&mut app, "new");
    for _ in 0..3 {
        note_result(&mut app, "reviewer-m", true);
    }
    assert!(!trips(&app), "the old model's failures");
    // Nor may the old one's success clear what the new one has failed.
    note_result(&mut app, "new", true);
    note_result(&mut app, "new", true);
    note_result(&mut app, "reviewer-m", false);
    note_result(&mut app, "new", true);
    assert!(trips(&app));

    app.reviewer.on = Default::default();
    app.reviewer.on.pending = 1;
    let (tx, _rx) = mpsc::channel(16);
    app.reviewer.mode = ReviewerMode::Off;
    handle_stream(&mut app, msg, &tx);
    assert!(app.hitl.is_some(), "the human is still asked");
    decide_hitl(&mut app, &tx, false);
    assert!(!trips(&app), "the denial is evidence against the old model");
}
