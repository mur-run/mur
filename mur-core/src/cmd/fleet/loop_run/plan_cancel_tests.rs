//! Running-job cancel while the router is still planning (PR 2823 review):
//! the job is `Running` from its claim, so `mur fleet cancel` must reach the
//! planning turn, not wait for the DAG. The router is a fake runtime on a
//! unix socket that writes the cancel when the planning turn arrives and then
//! holds the turn open, so only the poll can end it.
//!
//! `done_when: queue-empty`: once the only job is settled the next iteration
//! finds the queue empty and the loop ends `QueueDrained`, with no member turn.
//! Gated behind `MUR_TEST_SOCKETS=1` like the other socket tests.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{Arc, Mutex};

use mur_common::fleet::{Fleet, JobStatus};
use serde_json::{Value, json};

use super::*;
use crate::channel_writer::{CONTROL_PLANE_AGENT, plant_identity_for};
use crate::cmd::fleet::{control, jobs};

const ROUTER: &str = "orchestrator";
const RUN: &str = "plan-cancel-run";

/// The loop signs channel notes under the process-wide
/// `MUR_CHANNEL_REQUIRE_SIG`; hold the env lock with it unset (as
/// `cancel_tests` does) so a signature test cannot flip it mid-run.
fn quiet_env() -> mur_common::test_env::EnvGuard {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_CHANNEL_REQUIRE_SIG");
    envg
}

fn sockets_enabled() -> bool {
    let on = std::env::var("MUR_TEST_SOCKETS").as_deref() == Ok("1");
    if !on {
        eprintln!("skipping a planning-cancel test: set MUR_TEST_SOCKETS=1");
    }
    on
}

/// What the router does when the planning turn arrives, before it holds it.
#[derive(Clone, Copy)]
enum OnPlan {
    /// Cancel the claimed job.
    Cancel,
    /// Cancel the claimed job and engage the kill-switch.
    CancelAndStop,
}

/// A two-member fleet `dev` (planning needs more than one member) with no
/// static procedure, so the router plans. Returns the home and every method
/// the router saw.
fn fixture(on_plan: OnPlan, cancel_ok: bool) -> (tempfile::TempDir, Arc<Mutex<Vec<String>>>) {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    plant_identity_for(home, CONTROL_PLANE_AGENT);
    plant_identity_for(home, ROUTER);
    let fleet: Fleet = serde_yaml::from_str(&format!(
        "name: dev\nchannel_id: fleet-dev\nmembers: [m1, m2]\nrouter: {ROUTER}\ngoal: g\n\
         loop:\n  done_when: queue-empty\n"
    ))
    .unwrap();
    crate::cmd::fleet::store::save_fleet(home, &fleet).unwrap();
    mur_channel::ChannelService::open(home)
        .unwrap()
        .create_for_fleet(
            "dev",
            ROUTER,
            &["m1".into(), "m2".into()],
            mur_channel::service::ChannelOwner::Legacy,
        )
        .unwrap();
    let seen = router(home, on_plan, cancel_ok);
    (tmp, seen)
}

fn router(home: &Path, on_plan: OnPlan, cancel_ok: bool) -> Arc<Mutex<Vec<String>>> {
    let sock = home.join("router.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    std::fs::write(
        home.join("agents").join(ROUTER).join("running.lock"),
        json!({
            "schema": 1, "uuid": "u", "name": ROUTER, "pid": 1, "ppid": 1,
            "started_at": "t", "binary_version": "test", "proto_version": mur_common::build::A2A_PROTO_VERSION,
            "transports": { "stdio": true, "unix_socket": sock.to_str().unwrap() },
            "card_digest": "d", "capabilities": [],
        })
        .to_string(),
    )
    .unwrap();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = seen.clone();
    let home = home.to_path_buf();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { break };
            let (log, home) = (log.clone(), home.clone());
            std::thread::spawn(move || {
                let mut w = conn.try_clone().unwrap();
                let mut reader = BufReader::new(conn);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                let method = req["method"].as_str().unwrap_or("").to_string();
                log.lock().unwrap().push(method.clone());
                match method.as_str() {
                    "message/send" => {
                        // The job is claimed by now: cancel it, then hold the
                        // planning turn open until the loop hangs up.
                        let running = jobs::list_jobs_raw(&home, "dev")
                            .unwrap()
                            .into_iter()
                            .find(|j| j.status == JobStatus::Running)
                            .expect("the job is claimed before planning");
                        control::request_cancel(&home, "dev", &running.id).unwrap();
                        if matches!(on_plan, OnPlan::CancelAndStop) {
                            control::cmd_fleet_stop(&home, "dev").unwrap();
                        }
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
                    _ => {}
                }
            });
        }
    });
    seen
}

async fn run(home: &Path) -> (LoopStop, u32, f64) {
    let run = run_guarded(home, "dev", None, None, None, Some(RUN.into()), None, None);
    tokio::time::timeout(std::time::Duration::from_secs(30), run)
        .await
        .expect("a cancel during planning must end the planning turn")
        .unwrap()
}

fn job(home: &Path, id: &str) -> mur_common::fleet::Job {
    jobs::list_jobs_raw(home, "dev")
        .unwrap()
        .into_iter()
        .find(|j| j.id == id)
        .expect("job exists")
}

fn canceled_notes(home: &Path) -> Vec<f64> {
    mur_channel::ChannelService::open(home)
        .unwrap()
        .load_events("fleet-dev")
        .unwrap()
        .iter()
        .filter_map(|e| match super::job_events::classify_job_note(&e.payload) {
            super::job_events::JobNoteClassification::FleetJob(env) => match env.payload {
                super::job_events::FleetJobPayload::JobCanceled { spent_usd, .. } => {
                    Some(spent_usd)
                }
            },
            _ => None,
        })
        .collect()
}

/// A cancel that lands while the router plans ends the planning turn (the
/// router is asked to cancel it), never starts a DAG, closes the job
/// `Canceled` under this iteration's run id, records the spend on the run and
/// the `job_canceled` note, and the loop goes on to the next job.
#[tokio::test]
async fn a_cancel_during_planning_ends_the_turn_and_closes_the_job() {
    if !sockets_enabled() {
        return;
    }
    let _env = quiet_env();
    let (_tmp, seen) = fixture(OnPlan::Cancel, true);
    let home = _tmp.path();
    let first = jobs::enqueue_job(home, "dev", "first", "cli").unwrap();

    let (stop, iterations, spent) = run(home).await;
    assert_eq!(
        stop,
        LoopStop::QueueDrained,
        "the loop moved on, not stopped"
    );
    assert_eq!(iterations, 1, "the cancelled iteration is counted");
    let j = job(home, &first.id);
    assert_eq!(j.status, JobStatus::Canceled);
    assert_eq!(j.error.as_deref(), Some(super::cancel::CANCEL_JOB_ERROR));
    assert_eq!(j.run_id.as_deref(), Some("plan-cancel-run-0"));
    assert!(!control::canceled_path(home, "dev", &first.id).exists());
    let seen = seen.lock().unwrap();
    assert!(seen.iter().any(|m| m == "tasks/cancel"), "{seen:?}");
    assert_eq!(
        seen.iter().filter(|m| *m == "message/send").count(),
        1,
        "no DAG and no synthesis after the cancel: {seen:?}"
    );
    let notes = canceled_notes(home);
    assert_eq!(notes, vec![spent], "the note carries the run's spend");
}

/// The router refuses the `tasks/cancel`: its planning turn may still be
/// billing, so the job fails and the run ends instead of reading as a clean
/// cancel, as a member's refused cancel does.
#[tokio::test]
async fn a_refused_planning_cancel_fails_the_job_and_the_run() {
    if !sockets_enabled() {
        return;
    }
    let _env = quiet_env();
    let (_tmp, _) = fixture(OnPlan::Cancel, false);
    let home = _tmp.path();
    let first = jobs::enqueue_job(home, "dev", "first", "cli").unwrap();

    let (stop, iterations, spent) = run(home).await;
    assert_eq!(stop, LoopStop::IterationFailed);
    assert_eq!(iterations, 1, "a refused cancel counts the iteration");
    let (p, _) = crate::cmd::fleet::progress::load(home, "dev").expect("progress written");
    assert_eq!(p.iteration, 1);
    assert!(p.steps.is_empty(), "no stale plan in the progress file");
    assert!((p.spend_usd - spent).abs() < 1e-9);
    let j = job(home, &first.id);
    assert_eq!(j.status, JobStatus::Failed);
    let err = j.error.unwrap();
    assert!(
        err.starts_with(super::cancel::PLANNING_CANCEL_REFUSED),
        "{err}"
    );
    assert!(canceled_notes(home).is_empty(), "no clean cancel recorded");
    assert!(!control::canceled_path(home, "dev", &first.id).exists());
}

/// Stop outranks Cancel during planning too: the run ends `Stopped` with the
/// kill-switch's wording, and no clean cancel is recorded.
#[tokio::test]
async fn stop_outranks_a_cancel_during_planning() {
    if !sockets_enabled() {
        return;
    }
    let _env = quiet_env();
    let (_tmp, _) = fixture(OnPlan::CancelAndStop, true);
    let home = _tmp.path();
    let first = jobs::enqueue_job(home, "dev", "first", "cli").unwrap();

    let (stop, _, _) = run(home).await;
    assert_eq!(stop, LoopStop::Stopped);
    let j = job(home, &first.id);
    assert_eq!(j.status, JobStatus::Canceled);
    assert_eq!(
        j.error.as_deref(),
        Some(crate::cmd::fleet::plan_halt::STOPPED_TEXT)
    );
    assert!(canceled_notes(home).is_empty());
}
