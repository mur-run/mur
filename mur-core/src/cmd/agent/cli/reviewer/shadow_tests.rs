//! Task 10 gates: shadow records evidence and decides nothing (spec §9, CLI
//! half), runs only where a human is about to answer, and fails to silence.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use mur_common::hitl::reviewer::{ReviewerConfig, ReviewerMode};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::client::review;
use super::{ReviewerModel, ShadowSink, TurnOrigin, should_shadow};
use crate::cmd::agent::cli::app::App;
use crate::cmd::agent::cli::stream::{HitlRequest, StreamMsg};
use crate::cmd::agent::cli::{decide_hitl, handle_stream};

const TASK: &str = "t1";
const ALLOW: &str = r#"{"decision":"allow","matches_user_request":true,"blast_radius":"turn_track","reason":"user asked to clean build"}"#;
/// Long enough for a spawned task to finish on a loaded CI runner.
const SETTLE: Duration = Duration::from_millis(500);

enum Stub {
    Reply(&'static str),
    Fail,
    Sleep(Duration),
}

impl ReviewerModel for Stub {
    fn ask<'a>(&'a self, _s: &'a str, _u: &'a str) -> BoxFuture<'a, anyhow::Result<String>> {
        Box::pin(async move {
            match self {
                Stub::Reply(r) => Ok((*r).to_string()),
                Stub::Fail => Err(anyhow::anyhow!("backend down")),
                Stub::Sleep(d) => {
                    tokio::time::sleep(*d).await;
                    Ok(ALLOW.to_string())
                }
            }
        })
    }
}

#[derive(Default)]
struct Recorder(Mutex<Vec<Value>>);

impl ShadowSink for Recorder {
    fn send_verdict(&self, params: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        self.0.lock().unwrap().push(params);
        Box::pin(async { Ok(()) })
    }
}

fn req(hitl_id: &str, tool: &str, input: Value, eligible: bool) -> HitlRequest {
    HitlRequest {
        hitl_id: hitl_id.into(),
        step_id: None,
        tool_name: tool.into(),
        tool_input: input,
        deadline: std::time::Instant::now() + Duration::from_secs(300),
        declared_risk: None,
        reviewer_eligible: eligible,
    }
}

fn rm_build(hitl_id: &str) -> HitlRequest {
    req(
        hitl_id,
        "bash",
        json!({ "command": "rm -rf build/out" }),
        true,
    )
}

/// A TUI session in shadow mode, a typed turn `TASK`, and the recorder.
fn shadow_app() -> (App, Arc<Recorder>) {
    let mut app = App::test_fixture();
    app.cwd = Some(app.home.join("proj"));
    app.current_task_id = Some(TASK.into());
    let r = &mut app.reviewer;
    r.enabled = true;
    r.mode = ReviewerMode::Shadow;
    r.config = Some(ReviewerConfig {
        mode: ReviewerMode::Shadow,
        model: Some("reviewer-m".into()),
        ..Default::default()
    });
    r.note_turn(TASK, "clean the build output", TurnOrigin::Keystroke);
    let rec = Arc::new(Recorder::default());
    r.shadow.seams.model = Some(Arc::new(Stub::Reply(ALLOW)));
    r.shadow.seams.sink = Some(rec.clone());
    (app, rec)
}

fn gate(app: &mut App, r: HitlRequest, tx: &mpsc::Sender<StreamMsg>) {
    handle_stream(
        app,
        StreamMsg::Hitl {
            req: r,
            task_id: TASK.into(),
        },
        tx,
    );
}

fn recorded(rec: &Recorder) -> Vec<Value> {
    rec.0.lock().unwrap().clone()
}

/// Merge gate §9, CLI half: one shadow verdict, the gate still open, and the
/// human's answer — not the reviewer's — is what goes to `tool/hitl_respond`.
#[tokio::test]
async fn shadow_records_one_verdict_and_leaves_the_gate_to_the_human() {
    let (mut app, rec) = shadow_app();
    let (tx, mut rx) = mpsc::channel(16);
    gate(&mut app, rm_build("h1"), &tx);
    tokio::time::sleep(SETTLE).await;

    let sent = recorded(&rec);
    assert_eq!(sent.len(), 1, "exactly one shadow verdict");
    let p = &sent[0];
    assert_eq!(p["hitl_id"], "h1");
    assert_eq!(p["decision"], "allow");
    assert_eq!(p["model_id"], "reviewer-m");
    assert!(p.get("allow").is_none(), "a verdict is not an answer: {p}");
    assert!(
        p.get("surface").is_none(),
        "a verdict names no surface: {p}"
    );
    assert_eq!(
        app.hitl.as_ref().map(|r| r.hitl_id.as_str()),
        Some("h1"),
        "the allow verdict did not settle the gate"
    );
    assert!(rx.try_recv().is_err(), "nothing was dialled as a decision");

    // The human denies. The decision takes the `tool/hitl_respond` path (no
    // agent is running here, so the dial fails and says so on the stream)
    // and the reviewer is not asked again.
    decide_hitl(&mut app, &tx, false);
    assert!(app.hitl.is_none());
    let note = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("the human's answer was dialled")
        .expect("stream open");
    assert!(
        // `respond_hitl` reports an unreachable agent as `TurnLost` when a
        // turn is bound, as `Note` otherwise; both name the decision.
        matches!(&note, StreamMsg::Note(n) | StreamMsg::TurnLost { note: n, .. }
            if n.contains("failed to deliver decision")),
        "the deny went out through tool/hitl_respond: {note:?}"
    );
    assert_eq!(recorded(&rec).len(), 1, "no second verdict");
}

#[test]
fn the_deny_carries_the_cli_surface_and_the_token() {
    // A deny carries the token too, or the runtime records it under surface
    // `unknown` and never replays it (#2637).
    let home = tempfile::tempdir().unwrap();
    let token = mur_common::hitl::approval_token::load_or_create(home.path()).unwrap();
    let p = crate::cmd::agent::cli::stream::hitl_respond_params(home.path(), "h1", false, "cli");
    assert_eq!(p["allow"], false);
    assert_eq!(p["surface"], "cli");
    assert_eq!(p[mur_common::hitl::approval_token::PARAM], token);
}

#[tokio::test]
async fn a_verdict_carries_the_approval_token() {
    let (mut app, rec) = shadow_app();
    let token = mur_common::hitl::approval_token::load_or_create(&app.home).unwrap();
    let (tx, _rx) = mpsc::channel(16);
    gate(&mut app, rm_build("h1"), &tx);
    tokio::time::sleep(SETTLE).await;
    let sent = recorded(&rec);
    assert_eq!(sent[0][mur_common::hitl::approval_token::PARAM], token);
}

#[tokio::test]
async fn a_gate_shown_twice_is_reviewed_once() {
    let (mut app, rec) = shadow_app();
    let (tx, _rx) = mpsc::channel(16);
    gate(&mut app, rm_build("h1"), &tx);
    // Shown again (queued, then promoted): same id.
    app.hitl = None;
    gate(&mut app, rm_build("h1"), &tx);
    tokio::time::sleep(SETTLE).await;
    assert_eq!(recorded(&rec).len(), 1);
}

#[test]
fn should_shadow_refuses_every_ineligible_case() {
    let none = |f: &dyn Fn(&mut App, &mut HitlRequest)| {
        let (mut app, _rec) = shadow_app();
        let mut r = rm_build("h1");
        f(&mut app, &mut r);
        should_shadow(&app, TASK, &r)
    };
    let (app, _rec) = shadow_app();
    assert_eq!(
        should_shadow(&app, TASK, &rm_build("h1")),
        Some(vec!["clean the build output".to_string()]),
        "the baseline case does shadow"
    );
    assert!(
        none(&|a, _| a.reviewer.enabled = false).is_none(),
        "not the TUI"
    );
    assert!(
        none(&|a, _| a.reviewer.mode = ReviewerMode::Off).is_none(),
        "mode off"
    );
    assert!(
        none(&|a, _| a.reviewer.mode = ReviewerMode::On).is_none(),
        "mode on is not shadow"
    );
    assert!(
        none(&|_, r| r.reviewer_eligible = false).is_none(),
        "runtime said no"
    );
    assert!(
        none(&|a, _| a.reviewer.note_turn(TASK, "x", TurnOrigin::Generated)).is_none(),
        "a Generated turn"
    );
    assert!(
        none(&|a, _| a.reviewer.reset_conversation()).is_none(),
        "no recorded origin"
    );
    assert!(
        none(
            &|_, r| r.tool_input = json!({ "command": "rm -rf build sk-abcdefghijklmnopqrstuvwx" })
        )
        .is_none(),
        "redact_secrets fires"
    );
    assert!(
        none(&|_, r| r.tool_input =
            json!({ "command": "rm -rf https://user:hunter2@example.com/x" }))
        .is_none(),
        "redact_credentials fires"
    );
    assert!(
        none(&|a, _| a.reviewer.config.as_mut().unwrap().model = None).is_none(),
        "no model configured"
    );
}

#[test]
fn the_redaction_probes_really_fire() {
    // Guards the two redaction cases above against a redactor that stops
    // matching: then they would pass for the wrong reason.
    let s = "sk-abcdefghijklmnopqrstuvwx";
    assert_ne!(mur_common::redact::redact_secrets(s), s);
    let c = "https://user:hunter2@example.com/x";
    assert_ne!(mur_common::redact::redact_credentials(c), c);
}

#[tokio::test]
async fn review_is_none_on_timeout_error_and_off_schema_text() {
    let t = Duration::from_millis(50);
    let u = || "u".to_string();
    assert!(
        review(&Stub::Sleep(Duration::from_secs(5)), "m", t, u())
            .await
            .is_none()
    );
    assert!(review(&Stub::Fail, "m", t, u()).await.is_none());
    assert!(
        review(&Stub::Reply("sure, go ahead"), "m", t, u())
            .await
            .is_none()
    );
    let (reply, v) = review(&Stub::Reply(ALLOW), "m", t, u())
        .await
        .expect("on schema");
    assert!(reply.matches_user_request);
    assert_eq!(v.model_id, "m");
    assert!(v.snapshot_id.is_none(), "shadow never has a snapshot");
}

/// Shadow runs after the auto lanes: a gate `/auto` answers is never shown,
/// so it is never reviewed — even with the eligible flag forced on.
#[tokio::test]
async fn an_auto_answered_gate_is_not_shadowed() {
    let (mut app, rec) = shadow_app();
    app.auto_approve = true;
    let (tx, _rx) = mpsc::channel(16);
    let write = req("h1", "write_file", json!({ "path": "a.rs" }), true);
    assert_eq!(write.tier(), mur_common::hitl::RiskTier::Write);
    gate(&mut app, write, &tx);
    assert!(app.hitl.is_none(), "/auto answered the Write call");
    tokio::time::sleep(SETTLE).await;
    assert!(
        recorded(&rec).is_empty(),
        "no shadow dial for an auto-answered gate"
    );
}

#[tokio::test]
async fn a_failed_model_records_nothing_and_keeps_the_gate() {
    let (mut app, rec) = shadow_app();
    app.reviewer.shadow.seams.model = Some(Arc::new(Stub::Fail));
    let (tx, mut rx) = mpsc::channel(16);
    gate(&mut app, rm_build("h1"), &tx);
    tokio::time::sleep(SETTLE).await;
    assert!(recorded(&rec).is_empty());
    assert!(app.hitl.is_some());
    assert!(rx.try_recv().is_err(), "a reviewer failure is not surfaced");
}
