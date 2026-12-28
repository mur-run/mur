//! Task 10 gates: shadow records evidence and decides nothing (spec §9, CLI
//! half), runs only where a human is about to answer, and fails to silence.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use mur_common::hitl::reviewer::{ReviewerConfig, ReviewerMode};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::client::review;
use super::{ReviewerModel, ShadowPlan, ShadowSink, TurnOrigin, shadow_plan};
use crate::cmd::agent::cli::app::App;
use crate::cmd::agent::cli::stream::{HitlRequest, StreamMsg};
use crate::cmd::agent::cli::{decide_hitl, handle_stream};
use mur_common::hitl::reviewer::SkipReason;

pub(super) const TASK: &str = "t1";
/// The root the runtime sends; distinct from `shadow_app`'s cwd so a prompt
/// that states the cwd as the root is caught.
const TRACK_ROOT: &str = "/wire/track/root";
pub(super) const ALLOW: &str = r#"{"decision":"allow","matches_user_request":true,"blast_radius":"turn_track","reason":"user asked to delete build/out"}"#;
/// Long enough for a spawned task to finish on a loaded CI runner.
pub(super) const SETTLE: Duration = Duration::from_millis(500);

pub(super) enum Stub {
    Reply(&'static str),
    Fail,
    Truncated,
    Sleep(Duration),
}

impl ReviewerModel for Stub {
    fn ask<'a>(&'a self, _s: &'a str, _u: &'a str) -> BoxFuture<'a, anyhow::Result<String>> {
        Box::pin(async move {
            match self {
                Stub::Reply(r) => Ok((*r).to_string()),
                Stub::Truncated => Err(super::client::ReplyTruncated.into()),
                Stub::Fail => Err(anyhow::anyhow!("backend down")),
                Stub::Sleep(d) => {
                    tokio::time::sleep(*d).await;
                    Ok(ALLOW.to_string())
                }
            }
        })
    }
}

/// Verdicts in `.0`, skips in `.1`.
#[derive(Default)]
pub(super) struct Recorder(Mutex<Vec<Value>>, Mutex<Vec<Value>>);

impl ShadowSink for Recorder {
    fn send_verdict(&self, params: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        self.0.lock().unwrap().push(params);
        Box::pin(async { Ok(()) })
    }

    fn send_skip(&self, params: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        self.1.lock().unwrap().push(params);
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
        reviewer_ineligible: None,
        track_root: eligible.then(|| TRACK_ROOT.into()),
        turn_cwd: eligible.then(|| TRACK_ROOT.into()),
        call: serde_json::Value::Null,
    }
}

pub(super) fn rm_build(hitl_id: &str) -> HitlRequest {
    req(
        hitl_id,
        "bash",
        json!({ "command": "rm -rf build/out" }),
        true,
    )
}

/// A TUI session in shadow mode, a typed turn `TASK`, and the recorder.
pub(super) fn shadow_app() -> (App, Arc<Recorder>) {
    let mut app = App::test_fixture_unpersisted();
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
    r.note_turn(TASK, "delete build/out", TurnOrigin::Keystroke);
    let rec = Arc::new(Recorder::default());
    r.shadow.seams.model = Some(Arc::new(Stub::Reply(ALLOW)));
    r.shadow.seams.sink = Some(rec.clone());
    (app, rec)
}

pub(super) fn gate(app: &mut App, r: HitlRequest, tx: &mpsc::Sender<StreamMsg>) {
    handle_stream(
        app,
        StreamMsg::Hitl {
            req: r,
            task_id: TASK.into(),
        },
        tx,
    );
}

pub(super) fn recorded(rec: &Recorder) -> Vec<Value> {
    rec.0.lock().unwrap().clone()
}

pub(super) fn skipped(rec: &Recorder) -> Vec<Value> {
    rec.1.lock().unwrap().clone()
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
fn shadow_plan_names_every_skip_and_ignores_what_is_not_its_business() {
    let plan = |f: &dyn Fn(&mut App, &mut HitlRequest)| {
        let (mut app, _rec) = shadow_app();
        let mut r = rm_build("h1");
        f(&mut app, &mut r);
        shadow_plan(&app, TASK, &r)
    };
    let skip = |r| ShadowPlan::Skip(Some(r));
    assert_eq!(
        plan(&|_, _| {}),
        ShadowPlan::Review(vec!["delete build/out".to_string()]),
        "the baseline case does shadow"
    );
    // Shadow is not running: no record at all.
    assert_eq!(
        plan(&|a, _| a.reviewer.enabled = false),
        ShadowPlan::Nothing,
        "not the TUI"
    );
    assert_eq!(
        plan(&|a, _| a.reviewer.mode = ReviewerMode::Off),
        ShadowPlan::Nothing,
        "off"
    );
    assert_eq!(
        plan(&|a, _| a.reviewer.mode = ReviewerMode::On),
        ShadowPlan::Nothing,
        "on"
    );
    assert_eq!(
        plan(&|_, r| r.reviewer_eligible = false),
        ShadowPlan::Nothing,
        "out of scope, or an older runtime"
    );
    // The runtime excluded it: send the id, the runtime has the reason.
    assert_eq!(
        plan(&|_, r| {
            r.reviewer_eligible = false;
            r.reviewer_ineligible = Some("unparsed_command".into());
        }),
        ShadowPlan::Skip(None)
    );
    // Eligible, not judged: the CLI names why.
    assert_eq!(
        plan(&|a, _| a.reviewer.note_turn(TASK, "x", TurnOrigin::Generated)),
        skip(SkipReason::UntrustedOrigin),
        "a Generated turn"
    );
    assert_eq!(
        plan(&|a, _| a.reviewer.reset_conversation()),
        skip(SkipReason::UntrustedOrigin),
        "no recorded origin"
    );
    assert_eq!(
        plan(
            &|_, r| r.tool_input = json!({ "command": "rm -rf build sk-abcdefghijklmnopqrstuvwx" })
        ),
        skip(SkipReason::InputRedacted),
        "redact_secrets fires"
    );
    assert_eq!(
        plan(&|_, r| r.tool_input =
            json!({ "command": "rm -rf https://user:hunter2@example.com/x" })),
        skip(SkipReason::InputRedacted),
        "redact_credentials fires"
    );
    assert_eq!(
        plan(&|a, _| a.reviewer.config.as_mut().unwrap().model = None),
        skip(SkipReason::NoModel)
    );
    assert_eq!(plan(&|_, r| r.turn_cwd = None), skip(SkipReason::NoCwd));
    // PR-2 Task 2: no usable root narrows; it never falls back to the cwd.
    assert_eq!(
        plan(&|_, r| r.track_root = None),
        skip(SkipReason::NoTrackRoot)
    );
    // First failure wins: no model is checked before the origin.
    assert_eq!(
        plan(&|a, _| {
            a.reviewer.config.as_mut().unwrap().model = None;
            a.reviewer.note_turn(TASK, "x", TurnOrigin::Generated);
        }),
        skip(SkipReason::NoModel)
    );
}

/// The observed case: `rm abc.txt` answered from a suggested reply. One
/// skip record, no verdict, and the gate stays with the human.
#[tokio::test]
async fn a_generated_turn_sends_one_untrusted_origin_skip() {
    let (mut app, rec) = shadow_app();
    app.reviewer
        .note_turn(TASK, "rm abc.txt", TurnOrigin::Generated);
    let (tx, mut rx) = mpsc::channel(16);
    gate(&mut app, rm_build("h1"), &tx);
    app.hitl = None;
    gate(&mut app, rm_build("h1"), &tx);
    tokio::time::sleep(SETTLE).await;
    assert!(recorded(&rec).is_empty());
    let s = skipped(&rec);
    assert_eq!(s.len(), 1, "one record per gate: {s:?}");
    assert_eq!(s[0]["hitl_id"], "h1");
    assert_eq!(s[0]["reason"], "untrusted_origin");
    assert!(app.hitl.is_some());
    assert!(rx.try_recv().is_err(), "a skip is not surfaced");
}

#[tokio::test]
async fn an_ineligible_gate_sends_its_id_without_a_reason() {
    let (mut app, rec) = shadow_app();
    let (tx, _rx) = mpsc::channel(16);
    let mut r = req(
        "n1",
        "bash",
        json!({ "command": "rm probe.tmp && echo done" }),
        false,
    );
    r.reviewer_ineligible = Some("unparsed_command".into());
    gate(&mut app, r, &tx);
    tokio::time::sleep(SETTLE).await;
    let s = skipped(&rec);
    assert_eq!(s.len(), 1);
    assert_eq!(s[0]["hitl_id"], "n1");
    assert!(
        s[0].get("reason").is_none(),
        "the runtime's reason stands: {}",
        s[0]
    );
}

#[tokio::test]
async fn mode_off_sends_nothing() {
    let (mut app, rec) = shadow_app();
    app.reviewer.mode = ReviewerMode::Off;
    let (tx, _rx) = mpsc::channel(16);
    let mut r = req("n1", "bash", json!({ "command": "rm a && b" }), false);
    r.reviewer_ineligible = Some("unparsed_command".into());
    gate(&mut app, r, &tx);
    gate(&mut app, rm_build("h1"), &tx);
    tokio::time::sleep(SETTLE).await;
    assert!(recorded(&rec).is_empty() && skipped(&rec).is_empty());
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
async fn review_names_timeout_error_and_off_schema_text() {
    use super::client::ReviewFailure;
    let t = Duration::from_millis(50);
    let u = || "u".to_string();
    assert_eq!(
        review(&Stub::Sleep(Duration::from_secs(5)), "m", t, u(), true)
            .await
            .unwrap_err(),
        ReviewFailure::Timeout
    );
    assert_eq!(
        review(&Stub::Fail, "m", t, u(), true).await.unwrap_err(),
        ReviewFailure::Error
    );
    assert_eq!(
        review(&Stub::Reply("sure, go ahead"), "m", t, u(), true)
            .await
            .unwrap_err(),
        ReviewFailure::OffSchema
    );
    let (reply, v) = review(&Stub::Reply(ALLOW), "m", t, u(), true)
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
        recorded(&rec).is_empty() && skipped(&rec).is_empty(),
        "no shadow dial for an auto-answered gate"
    );
}

#[tokio::test]
async fn a_failed_model_records_a_skip_and_keeps_the_gate() {
    for (stub, code) in [
        (Stub::Fail, "model_error"),
        (Stub::Reply("sure, go ahead"), "off_schema"),
        (Stub::Truncated, "reply_truncated"),
    ] {
        let (mut app, rec) = shadow_app();
        app.reviewer.shadow.seams.model = Some(Arc::new(stub));
        let (tx, mut rx) = mpsc::channel(16);
        gate(&mut app, rm_build("h1"), &tx);
        tokio::time::sleep(SETTLE).await;
        assert!(recorded(&rec).is_empty());
        let s = skipped(&rec);
        assert_eq!(s.len(), 1, "{code}");
        assert_eq!(s[0]["reason"], code);
        let failures = app.reviewer.shadow.facts().failures;
        assert_eq!(failures, 1, "{code} counts for the breaker");
        assert!(app.hitl.is_some());
        assert!(rx.try_recv().is_err(), "a reviewer failure is not surfaced");
    }
}

/// A runtime from before `reply_truncated`: it refuses the unknown code.
#[derive(Default)]
struct OldRuntime(Recorder);

impl ShadowSink for OldRuntime {
    fn send_verdict(&self, params: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        self.0.send_verdict(params)
    }

    fn send_skip(&self, params: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        if params["reason"] == "reply_truncated" {
            return Box::pin(async { Err(anyhow::anyhow!("unknown variant")) });
        }
        self.0.send_skip(params)
    }
}

#[tokio::test]
async fn an_older_runtime_still_records_a_cut_off_reply() {
    let (mut app, _rec) = shadow_app();
    let old = Arc::new(OldRuntime::default());
    app.reviewer.shadow.seams.sink = Some(old.clone());
    app.reviewer.shadow.seams.model = Some(Arc::new(Stub::Truncated));
    let (tx, _rx) = mpsc::channel(16);
    gate(&mut app, rm_build("h1"), &tx);
    tokio::time::sleep(SETTLE).await;
    let s = skipped(&old.0);
    assert_eq!(s.len(), 1);
    assert_eq!(s[0]["reason"], "off_schema");
}

#[tokio::test]
async fn a_timed_out_model_records_model_timeout() {
    let (mut app, rec) = shadow_app();
    app.reviewer.config.as_mut().unwrap().timeout_ms = Some(20);
    app.reviewer.shadow.seams.model = Some(Arc::new(Stub::Sleep(Duration::from_secs(5))));
    let (tx, _rx) = mpsc::channel(16);
    gate(&mut app, rm_build("h1"), &tx);
    tokio::time::sleep(SETTLE).await;
    let s = skipped(&rec);
    assert_eq!(s.len(), 1);
    assert_eq!(s[0]["reason"], "model_timeout");
}

/// Records the user prompt it was handed.
#[derive(Default)]
pub(super) struct Capture(pub(super) Mutex<Vec<String>>);

impl ReviewerModel for Capture {
    fn ask<'a>(&'a self, _s: &'a str, u: &'a str) -> BoxFuture<'a, anyhow::Result<String>> {
        self.0.lock().unwrap().push(u.to_string());
        Box::pin(async { Ok(ALLOW.to_string()) })
    }
}

/// PR-2 Task 2 positive case: an eligible gate with a root reaches the model,
/// and the prompt states the runtime's root, not the CLI's cwd. A parser that
/// always yields `None` fails here instead of silently disabling review.
#[tokio::test]
async fn the_prompt_states_the_wire_track_root_not_the_cwd() {
    let (mut app, rec) = shadow_app();
    let cap = Arc::new(Capture::default());
    app.reviewer.shadow.seams.model = Some(cap.clone());
    let cwd = app.cwd.clone().unwrap();
    let (tx, _rx) = mpsc::channel(16);
    gate(&mut app, rm_build("h1"), &tx);
    tokio::time::sleep(SETTLE).await;

    let prompts = cap.0.lock().unwrap().clone();
    assert_eq!(prompts.len(), 1, "the model was asked once");
    assert!(
        prompts[0].contains(&format!("Turn track root: {TRACK_ROOT}\n")),
        "{}",
        prompts[0]
    );
    assert!(
        !prompts[0].contains(&format!("Turn track root: {}", cwd.display())),
        "the cwd is not passed off as the root"
    );
    assert!(
        prompts[0].contains(&format!("Working directory: {TRACK_ROOT}\n")),
        "the turn's cwd, not the CLI's: {}",
        prompts[0]
    );
    assert_eq!(recorded(&rec).len(), 1, "one verdict");
}

/// No root on an eligible gate: one `no_track_root` skip, the model is never
/// asked, and the gate stays with the human.
#[tokio::test]
async fn a_missing_track_root_skips_without_asking_the_model() {
    let (mut app, rec) = shadow_app();
    let cap = Arc::new(Capture::default());
    app.reviewer.shadow.seams.model = Some(cap.clone());
    let mut r = rm_build("h1");
    r.track_root = None;
    let (tx, _rx) = mpsc::channel(16);
    gate(&mut app, r, &tx);
    tokio::time::sleep(SETTLE).await;

    assert!(cap.0.lock().unwrap().is_empty(), "the model was not asked");
    assert!(recorded(&rec).is_empty(), "no verdict");
    let s = skipped(&rec);
    assert_eq!(s.len(), 1);
    assert_eq!(s[0]["reason"], "no_track_root");
    assert_eq!(app.hitl.as_ref().map(|r| r.hitl_id.as_str()), Some("h1"));
}

/// The code check behind the prompt: the model says allow, but the user never
/// wrote the path. Recorded as an ask, and denying it is not a mismatch.
#[tokio::test]
async fn an_allow_for_an_unnamed_path_is_recorded_as_an_ask() {
    let (mut app, rec) = shadow_app();
    // The fixture's first message names the path and would stay trusted.
    app.reviewer.reset_conversation();
    app.reviewer
        .note_turn(TASK, "delete the build output", TurnOrigin::Keystroke);
    let (tx, _rx) = mpsc::channel(16);
    gate(&mut app, rm_build("h1"), &tx);
    tokio::time::sleep(SETTLE).await;
    let sent = recorded(&rec);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["decision"], "ask");
    assert_eq!(
        sent[0]["reason"],
        mur_common::hitl::reviewer::named::UNNAMED_PATH_REASON
    );
    decide_hitl(&mut app, &tx, false);
    assert!(app.reviewer.shadow.facts().would_allow.is_empty());
    assert!(!app.reviewer.on.tripped);
}
