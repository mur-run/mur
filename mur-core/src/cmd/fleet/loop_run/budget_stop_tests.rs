//! #2082 through `run_guarded`: the loop's `cost_usd` held on actual spend,
//! end to end — the job, the stop reason, and what is (not) paid for after
//! the cap trips. Fake agents on unix sockets, so gated behind
//! `MUR_TEST_SOCKETS=1` like the other socket tests.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use mur_channel::ChannelService;
use mur_common::channel::EventKind;
use mur_common::fleet::{Fleet, FleetLoop, FleetStep};

use super::*;
use crate::channel_writer::{CONTROL_PLANE_AGENT, plant_identity_for};

const MARKER: &str = "RESEARCH_DONE";
const ROUTER: &str = "orchestrator";
pub(super) const MEMBER: &str = "member";
pub(super) const CHANNEL: &str = "fleet-dev";
/// What each fake turn reports, per direction.
const TURN_TOKENS: u64 = 1000;
/// `api`'s rates: one fake turn costs `TURN_TOKENS` × (in + out) / 1k.
const API_IN: f64 = 0.001;
const API_OUT: f64 = 0.002;
const MODELS: &str = "schema_version: 1\nmodels:\n  \
    sub:\n    provider: claude\n    model: opus\n    billing: subscription\n  \
    api:\n    provider: openai\n    model: gpt-x\n    billing: usage_billed\n    \
    input_cost_per_1k: 0.001\n    output_cost_per_1k: 0.002\n";

pub(super) fn turn_cost() -> f64 {
    (TURN_TOKENS as f64 / 1000.0) * (API_IN + API_OUT)
}

/// A one-step, marker-policy fleet whose router synthesises.
pub(super) fn home(member_model: &str, router_model: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    plant_identity_for(home, CONTROL_PLANE_AGENT);
    plant_identity_for(home, ROUTER);
    let fleet = Fleet {
        name: "dev".into(),
        display_name: String::new(),
        goal: "research question".into(),
        router: Some(ROUTER.into()),
        members: vec![MEMBER.into()],
        team_id: None,
        channel_id: CHANNEL.into(),
        procedure: vec![FleetStep {
            id: "s1".into(),
            member: MEMBER.into(),
            task: String::new(),
            depends_on: vec![],
            on_failure: Default::default(),
        }],
        rules: vec![],
        skills: vec![],
        loop_cfg: Some(FleetLoop {
            done_when: format!("marker:{MARKER}"),
            ..serde_yaml::from_str("{}").unwrap()
        }),
        parallel: None,
        hitl: None,
        requires_programs: vec![],
        limits: None,
        needs: vec![],
    };
    crate::cmd::fleet::store::save_fleet(home, &fleet).unwrap();
    ChannelService::open(home)
        .unwrap()
        .create_for_fleet(
            "dev",
            ROUTER,
            &[MEMBER.into()],
            mur_channel::service::ChannelOwner::Legacy,
        )
        .unwrap();
    std::fs::write(home.join("models.yaml"), MODELS).unwrap();
    super::cost_tests::plant_member(home, MEMBER, member_model);
    super::cost_tests::plant_member(home, ROUTER, router_model);
    dir
}

fn running_lock(home: &Path, name: &str, sock: &Path) {
    std::fs::write(
        home.join("agents").join(name).join("running.lock"),
        serde_json::json!({
            "schema": 1, "uuid": "u", "name": name, "pid": 1, "ppid": 1,
            "started_at": "t", "binary_version": "test", "proto_version": mur_common::build::A2A_PROTO_VERSION,
            "transports": { "stdio": true, "unix_socket": sock.to_str().unwrap() },
            "card_digest": "d", "capabilities": [],
        })
        .to_string(),
    )
    .unwrap();
}

/// A fake agent answering every request with a completed task of
/// `TURN_TOKENS` each way, split onto `share` when given. Returns how many
/// requests it answered.
pub(super) fn serve(
    home: &Path,
    name: &str,
    text: &'static str,
    share: Option<&'static str>,
    on_delegate: impl Fn() + Send + 'static,
) -> Arc<AtomicUsize> {
    serve_then(home, name, text, share, on_delegate, || {})
}

/// [`serve`], plus `before_reply` run for a delegate right before its answer
/// goes on the wire. A side effect that must be on disk by the time the loop
/// sees the turn's spend belongs here, not in `on_delegate`: the loop can only
/// read the reply after this returns, so the effect is guaranteed to exist
/// before the cap decision, with no timing race. The DAG's first halt-signal
/// poll while the dial is open is one `STOP_POLL_INTERVAL` out, so the effect
/// is not seen early either — a turn halted before it answers spent nothing,
/// and then no cap was reached to win over it (#2815).
fn serve_then(
    home: &Path,
    name: &str,
    text: &'static str,
    share: Option<&'static str>,
    on_delegate: impl Fn() + Send + 'static,
    before_reply: impl Fn() + Send + 'static,
) -> Arc<AtomicUsize> {
    use std::io::{BufRead, BufReader, Write};
    let sock: PathBuf = home.join(format!("{name}.sock"));
    let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    running_lock(home, name, &sock);
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { break };
            let mut w = conn.try_clone().unwrap();
            let mut line = String::new();
            if BufReader::new(conn).read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
            if req["method"] == "tasks/get" || req["method"] == "tasks/cancel" {
                let _ = writeln!(
                    w,
                    "{}",
                    serde_json::json!({"jsonrpc":"2.0","id":req["id"],"result":{}})
                );
                continue;
            }
            counted.fetch_add(1, Ordering::SeqCst);
            if req["method"] == "channel/delegate" {
                on_delegate();
            }
            let mut usage =
                serde_json::json!({ "input_tokens": TURN_TOKENS, "output_tokens": TURN_TOKENS });
            if let Some(key) = share {
                usage["by_model"] = serde_json::json!([{
                    "registry_key": key, "input_tokens": TURN_TOKENS, "output_tokens": TURN_TOKENS,
                }]);
            }
            let task = serde_json::json!({
                "id": req["params"]["task_id"],
                "status": { "state": "completed" },
                "usage": usage,
                "messages": [{ "role": "agent", "parts": [{ "kind": "text", "text": text }] }],
            });
            if req["method"] == "channel/delegate" {
                before_reply();
            }
            let _ = writeln!(
                w,
                "{}",
                serde_json::json!({"jsonrpc":"2.0","id":req["id"],"result":task})
            );
        }
    });
    calls
}

/// The member posts its findings, carrying the marker, as a real one would.
fn member_posts(home: &Path) -> impl Fn() + Send + 'static {
    let home = home.to_path_buf();
    move || {
        ChannelService::open(&home)
            .unwrap()
            .append(
                CHANNEL,
                ChannelActor::Agent { id: MEMBER.into() },
                EventKind::Message,
                serde_json::json!({ "text": format!("findings\n{MARKER}") }),
                None,
            )
            .unwrap();
    }
}

pub(super) fn sockets_enabled(test: &str) -> bool {
    let on = std::env::var("MUR_TEST_SOCKETS").as_deref() == Ok("1");
    if !on {
        eprintln!("skipping {test}: set MUR_TEST_SOCKETS=1");
    }
    on
}

/// The only member turn carries the total past the cap. The run ends
/// `Budget` with the job canceled on the cap's reason — and the router's
/// synthesis, another paid turn, is never asked for.
#[tokio::test]
async fn a_cap_reached_by_the_last_turn_stops_on_budget_without_a_synthesis() {
    if !sockets_enabled("a_cap_reached_by_the_last_turn") {
        return;
    }
    let dir = home("api", "api");
    let home = dir.path();
    let _member = serve(home, MEMBER, "findings", None, member_posts(home));
    let router = serve(home, ROUTER, "the report", None, || {});
    let job = crate::cmd::fleet::jobs::enqueue_job(home, "dev", "the job", "cli").unwrap();

    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_FLEET_COST_PER_1K");
    let cap = turn_cost() / 2.0;
    let (stop, iterations, spent) =
        run_guarded(home, "dev", None, None, Some(cap), None, None, None)
            .await
            .unwrap();

    assert_eq!((stop, iterations), (LoopStop::Budget, 1));
    assert_eq!(
        router.load(Ordering::SeqCst),
        0,
        "a tripped cap must not pay for a synthesis"
    );
    assert!(
        (spent - turn_cost()).abs() < 1e-9,
        "only the member's turn is billed: spent {spent}, expected {}",
        turn_cost()
    );
    let job = crate::cmd::fleet::jobs::list_jobs(home, "dev")
        .unwrap()
        .into_iter()
        .find(|j| j.id == job.id)
        .unwrap();
    assert_eq!(job.status, JobStatus::Canceled);
    assert!(
        job.error
            .as_deref()
            .unwrap_or_default()
            .starts_with(crate::cmd::fleet::oneshot_budget::BUDGET_STOP_REASON),
        "job error: {:?}",
        job.error
    );
    let (p, _) = crate::cmd::fleet::progress::load(home, "dev").expect("progress written");
    assert!((p.spend_usd - spent).abs() < 1e-9);
}

/// A fleet whose every primary is free can still spend: the member's turn is
/// answered by a metered fallback. The loop holds that spend to `cost_usd`,
/// as a one-shot run does — it no longer drops the cap for "cannot spend".
#[tokio::test]
async fn a_free_fleet_is_still_capped_when_a_fallback_bills() {
    if !sockets_enabled("a_free_fleet_is_still_capped") {
        return;
    }
    let dir = home("sub", "sub");
    let home = dir.path();
    let _member = serve(home, MEMBER, "findings", Some("api"), member_posts(home));
    let router = serve(home, ROUTER, "the report", None, || {});

    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_FLEET_COST_PER_1K");
    let cap = turn_cost() / 2.0;
    let (stop, _, spent) = run_guarded(home, "dev", None, None, Some(cap), None, None, None)
        .await
        .unwrap();

    assert_eq!(
        stop,
        LoopStop::Budget,
        "the metered fallback reached the cap"
    );
    assert!((spent - turn_cost()).abs() < 1e-9, "spent {spent}");
    assert_eq!(router.load(Ordering::SeqCst), 0);
}

/// A pause requested while the turn that reaches the cap is in flight: the cap
/// wins, so the run ends on `Budget` (job canceled) instead of recording a
/// pause checkpoint for an iteration the cap already killed.
#[tokio::test]
async fn a_cap_reached_while_a_pause_is_pending_stops_on_budget() {
    if !sockets_enabled("a_cap_reached_while_a_pause_is_pending") {
        return;
    }
    const RUN: &str = "run-cap-and-pause";
    let dir = home("api", "api");
    let home = dir.path();
    let post = member_posts(home);
    let pause_home = home.to_path_buf();
    // The pause is on disk before the member's answer is sent, so it is
    // always pending when the turn that reaches the cap is recorded — no race
    // on whether the loop saw it. It is not read while the dial is open (the
    // first poll is one interval out), which would halt the turn before it
    // spends anything and leave no cap to win (#2815).
    let _member = serve_then(home, MEMBER, "findings", None, post, move || {
        std::fs::write(
            crate::cmd::fleet::control::paused_path(&pause_home, "dev"),
            format!("run_id: {RUN}\nrequested_at: t\n"),
        )
        .unwrap();
    });
    let _router = serve(home, ROUTER, "the report", None, || {});
    let job = crate::cmd::fleet::jobs::enqueue_job(home, "dev", "the job", "cli").unwrap();

    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_FLEET_COST_PER_1K");
    let cap = turn_cost() / 2.0;
    let (stop, _, _) = run_guarded(
        home,
        "dev",
        None,
        None,
        Some(cap),
        Some(RUN.into()),
        None,
        None,
    )
    .await
    .unwrap();

    assert_eq!(stop, LoopStop::Budget);
    let job = crate::cmd::fleet::jobs::list_jobs(home, "dev")
        .unwrap()
        .into_iter()
        .find(|j| j.id == job.id)
        .unwrap();
    assert_eq!(job.status, JobStatus::Canceled);
}
