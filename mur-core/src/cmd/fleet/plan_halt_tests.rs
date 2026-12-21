//! #2502: the kill-switch during router planning. The router is a fake
//! runtime on a real unix socket that holds `message/send` open, as the
//! issue's fake Ollama did, so only the stop poll can end the dial.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mur_common::fleet::{Fleet, Job, JobStatus};
use serde_json::{Value, json};

use super::super::loop_run::LoopStop;
use super::super::plan::{HALT_USAGE_GRACE, PlanHalt, plan_via_router_metered};
use super::*;
use crate::executor::dag::StopSignal;

/// Generous over the 1 s poll, far under the dial's own idle timeout.
const STOP_BOUND: Duration = Duration::from_secs(5);

fn fleet() -> Fleet {
    serde_yaml::from_str(
        "name: vstop\nchannel_id: fleet-vstop\nmembers: [vpm, vqa]\nrouter: vpm\ngoal: g\n",
    )
    .unwrap()
}

/// Every request the fake router saw, as `(method, params)`.
type Seen = Arc<Mutex<Vec<(String, Value)>>>;

/// Register a running `name` whose `message/send` never answers (the
/// connection is held until the client hangs up) and whose `tasks/cancel`
/// is answered by `cancel_ok`.
fn hung_router(home: &Path, name: &str, cancel_ok: bool) -> Seen {
    hung_router_answering(home, name, cancel_ok, None)
}

/// [`hung_router`] that also answers `tasks/get` with `task` (#2858).
fn hung_router_answering(home: &Path, name: &str, cancel_ok: bool, task: Option<Value>) -> Seen {
    let sock = home.join(format!("{name}.sock"));
    let listener = UnixListener::bind(&sock).unwrap();
    let dir = home.join("agents").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("running.lock"),
        json!({
            "schema": 1, "uuid": format!("u-{name}"), "name": name, "pid": 1, "ppid": 1,
            "started_at": "t", "binary_version": "test", "proto_version": mur_common::build::A2A_PROTO_VERSION,
            "transports": { "stdio": true, "unix_socket": sock.to_str().unwrap() },
            "card_digest": "d", "capabilities": [],
        })
        .to_string(),
    )
    .unwrap();
    let seen: Seen = Arc::default();
    let log = seen.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { break };
            let log = log.clone();
            let task = task.clone();
            std::thread::spawn(move || {
                let mut w = conn.try_clone().unwrap();
                let mut reader = BufReader::new(conn);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                let method = req["method"].as_str().unwrap_or("").to_string();
                log.lock()
                    .unwrap()
                    .push((method.clone(), req["params"].clone()));
                match method.as_str() {
                    // Hold the planning turn open: wait for the hang-up.
                    "message/send" => {
                        let mut rest = String::new();
                        let _ = reader.read_line(&mut rest);
                    }
                    "tasks/cancel" => {
                        let reply = if cancel_ok {
                            json!({"jsonrpc": "2.0", "id": req["id"], "result": {"state": "canceled"}})
                        } else {
                            json!({"jsonrpc": "2.0", "id": req["id"],
                                "error": {"code": -32000, "message": "refused"}})
                        };
                        let _ = writeln!(w, "{reply}");
                    }
                    "tasks/get" if task.is_some() => {
                        // A task carrying `error` is answered as a JSON-RPC error.
                        let reply = match task.as_ref().and_then(|t| t.get("error")) {
                            Some(err) => json!({"jsonrpc": "2.0", "id": req["id"], "error": err}),
                            None => json!({"jsonrpc": "2.0", "id": req["id"], "result": task}),
                        };
                        let _ = writeln!(w, "{reply}");
                    }
                    _ => {}
                }
            });
        }
    });
    seen
}

/// A stop signal that trips once `after` has passed.
fn stop_after(after: Duration) -> StopSignal {
    let at = Instant::now() + after;
    Arc::new(move || Instant::now() >= at)
}

/// Run the planning dial off the test thread, so a regression (the dial
/// never ending) fails the bound instead of hanging the suite.
fn plan_bounded(
    home: &Path,
    stop: StopSignal,
    bound: Duration,
) -> Option<super::super::plan::RouterTurn> {
    plan_bounded_until(home, stop, bound, None)
}

/// [`plan_bounded`] for a run whose deadline is `deadline_at`.
fn plan_bounded_until(
    home: &Path,
    stop: StopSignal,
    bound: Duration,
    deadline_at: Option<Instant>,
) -> Option<super::super::plan::RouterTurn> {
    let home = home.to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let turn = plan_via_router_metered(&home, &fleet(), "g", &[], Some(&stop), deadline_at);
        let _ = tx.send(turn);
    });
    rx.recv_timeout(bound).ok()
}

/// The issue's scenario: the router has sent nothing yet when the stop
/// lands. The dial ends within the bound, the router is asked to cancel the
/// very id this side sent, and no plan comes back to broadcast.
#[test]
fn a_stop_during_planning_ends_the_dial_and_cancels_the_routers_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let seen = hung_router(tmp.path(), "vpm", true);
    let started = Instant::now();
    let turn = plan_bounded(
        tmp.path(),
        stop_after(Duration::from_millis(200)),
        STOP_BOUND,
    )
    .expect("planning must end once the kill-switch trips");
    assert!(started.elapsed() < STOP_BOUND);
    assert!(
        matches!(turn.halt, Some(PlanHalt::Stopped)),
        "{:?}",
        turn.halt
    );
    assert!(turn.plan.is_none());

    let seen = seen.lock().unwrap();
    let sent = seen
        .iter()
        .find(|(m, _)| m == "message/send")
        .expect("planning sent");
    let cancel = seen
        .iter()
        .find(|(m, _)| m == "tasks/cancel")
        .expect("cancel sent");
    let id = sent.1["task_id"]
        .as_str()
        .expect("planning carries its own id");
    assert!(id.starts_with("plan-"), "{id}");
    assert_eq!(cancel.1["id"], id, "cancel must name the planning turn");
}

/// A refused cancel is not a clean stop: the router may still be spending.
#[test]
fn a_refused_router_cancel_is_reported_not_swallowed() {
    let tmp = tempfile::tempdir().unwrap();
    hung_router(tmp.path(), "vpm", false);
    let turn = plan_bounded(
        tmp.path(),
        stop_after(Duration::from_millis(200)),
        STOP_BOUND,
    )
    .expect("planning must end once the kill-switch trips");
    assert!(
        matches!(turn.halt, Some(PlanHalt::CancelRefused(_))),
        "{:?}",
        turn.halt
    );
}

/// #2858: the halted turn still billed up to the halt. The router's record
/// of it is read back and returned, so the cost guard counts it.
#[test]
fn a_halted_planning_turn_bills_what_the_router_recorded() {
    let tmp = tempfile::tempdir().unwrap();
    let ended = json!({"state": "canceled",
        "usage": {"input_tokens": 1200, "output_tokens": 34}});
    let seen = hung_router_answering(tmp.path(), "vpm", true, Some(ended));
    let turn = plan_bounded(
        tmp.path(),
        stop_after(Duration::from_millis(200)),
        STOP_BOUND,
    )
    .expect("planning must end once the kill-switch trips");
    assert!(
        matches!(turn.halt, Some(PlanHalt::Stopped)),
        "{:?}",
        turn.halt
    );
    assert_eq!((turn.usage.input, turn.usage.output), (1200, 34));
    let seen = seen.lock().unwrap();
    let id = seen
        .iter()
        .find(|(m, _)| m == "message/send")
        .and_then(|(_, p)| p["task_id"].as_str().map(str::to_string))
        .expect("planning carries its own id");
    let get = seen
        .iter()
        .find(|(m, _)| m == "tasks/get")
        .expect("usage asked for");
    assert_eq!(
        get.1["id"],
        id.as_str(),
        "the usage must be the planning turn's"
    );
}

/// #2858 review: a router whose turn keeps reporting `working` after the
/// cancel cannot hold the kill-switch past the run's deadline — the spend
/// read-back is bounded by it, as a failed DAG step's is, not by the fixed
/// 120 s ceiling.
#[test]
fn a_halted_turns_spend_read_back_stops_at_the_runs_deadline() {
    let tmp = tempfile::tempdir().unwrap();
    let never_ends = json!({"state": "working"});
    hung_router_answering(tmp.path(), "vpm", true, Some(never_ends));
    let started = Instant::now();
    let turn = plan_bounded_until(
        tmp.path(),
        stop_after(Duration::from_millis(200)),
        STOP_BOUND,
        Some(Instant::now() + Duration::from_secs(1)),
    )
    .expect("the read-back must end at the run's deadline");
    assert!(started.elapsed() < STOP_BOUND);
    assert!(
        matches!(turn.halt, Some(PlanHalt::Stopped)),
        "{:?}",
        turn.halt
    );
    assert!(
        turn.usage.is_zero(),
        "a turn still running has no known spend"
    );
}

/// #2858 re-review: with the run's deadline far off, a router still
/// answering `working` after the cancel holds the kill-switch only for
/// [`HALT_USAGE_GRACE`], not the 120 s late-usage ceiling.
#[test]
fn a_halted_turns_spend_read_back_is_short_even_with_a_distant_deadline() {
    let tmp = tempfile::tempdir().unwrap();
    let never_ends = json!({"state": "working"});
    hung_router_answering(tmp.path(), "vpm", true, Some(never_ends));
    let bound = HALT_USAGE_GRACE + STOP_BOUND;
    let started = Instant::now();
    let turn = plan_bounded_until(
        tmp.path(),
        stop_after(Duration::from_millis(200)),
        bound,
        Some(Instant::now() + Duration::from_secs(600)),
    )
    .expect("the read-back must end within the halt grace");
    assert!(started.elapsed() < bound);
    assert!(
        matches!(turn.halt, Some(PlanHalt::Stopped)),
        "{:?}",
        turn.halt
    );
    assert!(
        turn.usage.is_zero(),
        "a turn still running has no known spend"
    );
}

/// #2858 review: a spend the router cannot report is said in the fleet's
/// channel — an unattended run's stderr may have no reader.
#[test]
fn an_unknown_planning_spend_is_noted_in_the_fleets_channel() {
    let tmp = tempfile::tempdir().unwrap();
    // The note is a System event, signed by the control plane; under
    // MUR_CHANNEL_REQUIRE_SIG an unsigned one is refused (#2145).
    let control_plane = tmp
        .path()
        .join("agents")
        .join(mur_channel::verify::CONTROL_PLANE_AGENT);
    std::fs::create_dir_all(&control_plane).unwrap();
    mur_common::identity::AgentIdentity::generate()
        .save(&control_plane)
        .unwrap();
    let svc = mur_channel::ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_fleet(
            "vstop",
            "vpm",
            &["vpm".into(), "vqa".into()],
            mur_channel::service::ChannelOwner::Legacy,
        )
        .unwrap();
    assert_eq!(ch.id, fleet().channel_id);
    let forgotten = json!({"error": {"code": -32000, "message": "task not found"}});
    hung_router_answering(tmp.path(), "vpm", true, Some(forgotten));
    let turn = plan_bounded(
        tmp.path(),
        stop_after(Duration::from_millis(200)),
        STOP_BOUND,
    )
    .expect("planning must end once the kill-switch trips");
    assert!(turn.usage.is_zero());
    let noted = svc.load_events(&ch.id).unwrap().iter().any(|e| {
        e.payload
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|t| t.contains("spend unknown") && t.contains("router vpm"))
    });
    assert!(noted, "no spend-unknown note in the fleet's channel");
}

/// #2871: a spend-unknown note the channel refuses is reported, not dropped.
/// Under MUR_CHANNEL_REQUIRE_SIG with no control-plane key, the system note
/// cannot be signed, so the append must fail and the warning must say where.
#[test]
fn a_refused_spend_unknown_note_is_reported_not_swallowed() {
    let tmp = tempfile::tempdir().unwrap();
    let svc = mur_channel::ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_fleet(
            "vstop",
            "vpm",
            &["vpm".into(), "vqa".into()],
            mur_channel::service::ChannelOwner::Legacy,
        )
        .unwrap();
    let notes = |svc: &mur_channel::ChannelService| {
        svc.load_events(&ch.id)
            .unwrap()
            .iter()
            .filter(|e| e.payload.get("text").is_some())
            .count()
    };

    // Same fixture, enforcement off: the note lands and nothing is reported,
    // so the refusal below is the signature check and nothing else.
    let mut _env = mur_common::test_env::EnvGuard::unset(["MUR_CHANNEL_REQUIRE_SIG"]);
    let mut report = Vec::new();
    super::super::plan::note_or_report(
        tmp.path(),
        &ch.id,
        "spend-unknown",
        "spend unknown",
        &mut report,
    );
    assert!(report.is_empty(), "{}", String::from_utf8_lossy(&report));
    assert_eq!(notes(&svc), 1);

    _env.set_var("MUR_CHANNEL_REQUIRE_SIG", "1");
    let mut report = Vec::new();
    super::super::plan::note_or_report(
        tmp.path(),
        &ch.id,
        "spend-unknown",
        "spend unknown",
        &mut report,
    );
    let said = String::from_utf8_lossy(&report);
    assert!(
        said.contains("could not record spend-unknown note") && said.contains(&ch.id),
        "the refusal must name the channel: {said}"
    );
    assert!(
        said.contains("refusing to write an unsigned event"),
        "the refusal must be the signature check: {said}"
    );
    assert_eq!(
        notes(&svc),
        1,
        "a refused note must not land in the channel"
    );
}

/// With no stop, nothing is cancelled: the poll only reads the signal.
#[test]
fn an_untripped_signal_cancels_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let seen = hung_router(tmp.path(), "vpm", true);
    // Never trips; the hung router keeps the dial open past two polls.
    let two_polls = Duration::from_millis(2_500);
    assert!(plan_bounded(tmp.path(), Arc::new(|| false), two_polls).is_none());
    assert!(
        !seen
            .lock()
            .unwrap()
            .iter()
            .any(|(m, _)| m == "tasks/cancel"),
        "an untripped signal must not cancel the router"
    );
}

fn running_job() -> Job {
    Job {
        id: "j1".into(),
        text: "t".into(),
        source: "cli".into(),
        status: JobStatus::Running,
        created_at: "t0".into(),
        started_at: Some("t0".into()),
        finished_at: None,
        run_id: None,
        result: None,
        error: None,
        spent_usd: None,
    }
}

#[test]
fn a_clean_planning_stop_cancels_the_job_and_stops_the_loop() {
    let mut job = running_job();
    let stop = settle(PlanHalt::Stopped, Some(&mut job), "run-1");
    assert_eq!(stop, LoopStop::Stopped);
    assert_eq!(job.status, JobStatus::Canceled);
    assert_eq!(job.run_id.as_deref(), Some("run-1"));
    assert!(job.finished_at.is_some());
    assert_eq!(job.error.as_deref(), Some(STOPPED_TEXT));
}

#[test]
fn a_refused_planning_cancel_fails_the_job_and_the_loop() {
    let mut job = running_job();
    let stop = settle(
        PlanHalt::CancelRefused(anyhow::anyhow!("refused")),
        Some(&mut job),
        "",
    );
    assert_eq!(stop, LoopStop::IterationFailed);
    assert_eq!(job.status, JobStatus::Failed);
    // No run id yet (one-shot planning precedes it): none is invented.
    assert!(job.run_id.is_none());
    let err = job.error.unwrap();
    assert!(
        err.starts_with(REFUSED_TEXT) && err.ends_with("refused"),
        "{err}"
    );
}
