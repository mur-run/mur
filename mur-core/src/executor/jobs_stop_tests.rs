//! #3313: ending a `parallel_jobs` batch early, with `mur job stop` or at its
//! deadline. Fake members on unix sockets, so gated behind `MUR_TEST_SOCKETS=1`
//! like the executor's own stop tests.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};

use super::tests::{explicit, grant_home};
use super::*;
use crate::executor::dag::stop_gaps_tests::{
    Gate, assert_members_ok, canceled_task, ended_with_usage, fake_member, ok, rpc_err,
    sockets_enabled,
};
use crate::run_status::{RunState, State, store};
use mur_common::pipeline::PipelineStatus;

/// What a fake member saw, and the turn it is holding open.
#[derive(Clone, Default)]
struct Seen {
    /// Opens when the first delegation arrives.
    started: Gate,
    delegates: Arc<AtomicUsize>,
    cancels: Arc<AtomicUsize>,
    /// `limits` of the last delegation.
    limits: Arc<Mutex<Value>>,
}

/// Member `coder` holds every turn until it is cancelled. `refuse`: it answers
/// the cancel with an error instead of accepting it.
fn holding_member(home: &Path, refuse: bool) -> Seen {
    let seen = Seen::default();
    let (s, released) = (seen.clone(), Gate::default());
    fake_member(home, "coder", move |method, req| match method {
        "channel/delegate" => {
            s.delegates.fetch_add(1, Ordering::SeqCst);
            *s.limits.lock().unwrap() = req["params"]["limits"].clone();
            s.started.open();
            released.wait();
            canceled_task(req)
        }
        "tasks/cancel" => {
            s.cancels.fetch_add(1, Ordering::SeqCst);
            released.open();
            if refuse {
                rpc_err(req, "cancel refused")
            } else {
                ok(req, json!({}))
            }
        }
        "tasks/get" => ended_with_usage(req),
        _ => ok(req, json!({})),
    });
    seen
}

/// Two jobs for `coder`, one at a time, so the second is waiting while the
/// first one's turn is held.
async fn dispatch_two(home: &Path, project: &Path, deadline: Option<Duration>) -> Dispatched {
    let jobs: Vec<Job> = ["one", "two"]
        .map(|d| Job {
            description: d.into(),
            assignee: "coder".into(),
        })
        .into();
    let opts = DispatchAs {
        deadline,
        ..Default::default()
    };
    dispatch_parallel_jobs_as(home, &jobs, Some(1), false, &explicit(project), opts)
        .await
        .unwrap()
}

/// `mur job stop <run_id>` once the first member turn is in flight.
async fn stop_mid_turn(home: &Path, run_id: &str, seen: &Seen) {
    let started = seen.started.clone();
    tokio::task::spawn_blocking(move || started.wait())
        .await
        .unwrap();
    let action = crate::cmd::job::JobAction::Stop {
        run_id: run_id.into(),
    };
    crate::cmd::job::run(home, action).await.unwrap();
}

fn record(home: &Path, run_id: &str) -> RunState {
    store::load(home, run_id).unwrap().expect("run recorded")
}

fn reasons(record: &RunState) -> Vec<&str> {
    record
        .steps
        .iter()
        .filter_map(|s| s.error.as_deref())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_stop_cancels_the_turn_in_flight_and_starts_no_waiting_job() {
    if !sockets_enabled("a_job_stop_cancels_the_turn_in_flight") {
        return;
    }
    let (tmp, project) = grant_home("coder", true);
    let home = tmp.path();
    let seen = holding_member(home, false);
    let d = dispatch_two(home, &project, None).await;
    stop_mid_turn(home, &d.run_id, &seen).await;

    let out = d.handle.await.unwrap().unwrap();
    assert_members_ok(home);
    assert_eq!(out.status, PipelineStatus::Stopped);
    assert_eq!(seen.cancels.load(Ordering::SeqCst), 1);
    assert_eq!(
        seen.delegates.load(Ordering::SeqCst),
        1,
        "the waiting job started after the stop"
    );
    let rec = record(home, &d.run_id);
    assert_eq!(rec.state, State::Stopped);
    let why = reasons(&rec);
    assert_eq!(why.len(), 2, "{:?}", rec.steps);
    assert!(why.iter().all(|w| w.contains("mur job stop")), "{why:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_stop_the_member_refuses_ends_failed() {
    if !sockets_enabled("a_job_stop_the_member_refuses_ends_failed") {
        return;
    }
    let (tmp, project) = grant_home("coder", true);
    let home = tmp.path();
    let seen = holding_member(home, true);
    let d = dispatch_two(home, &project, None).await;
    stop_mid_turn(home, &d.run_id, &seen).await;

    let out = d.handle.await.unwrap().unwrap();
    assert_members_ok(home);
    assert_eq!(out.status, PipelineStatus::Failed);
    assert_eq!(record(home, &d.run_id).state, State::Failed);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_batch_deadline_cancels_what_runs_and_starts_nothing_more() {
    if !sockets_enabled("the_batch_deadline_cancels_what_runs") {
        return;
    }
    let (tmp, project) = grant_home("coder", true);
    let home = tmp.path();
    let seen = holding_member(home, false);
    let d = dispatch_two(home, &project, Some(Duration::from_secs(1))).await;

    let out = d.handle.await.unwrap().unwrap();
    assert_members_ok(home);
    assert_eq!(out.status, PipelineStatus::Stopped);
    assert_eq!(seen.cancels.load(Ordering::SeqCst), 1);
    assert_eq!(seen.delegates.load(Ordering::SeqCst), 1);
    let rec = record(home, &d.run_id);
    assert_eq!(rec.state, State::Stopped);
    let why = reasons(&rec);
    assert_eq!(why.len(), 2, "{:?}", rec.steps);
    assert!(why.iter().all(|w| w.contains("deadline (1s)")), "{why:?}");
}

/// The user's `parallel_jobs.deadline` holds against a longer one asked for,
/// and the member is never handed the batch's clock in place of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_configured_deadline_cannot_be_extended_and_is_not_sent_to_the_member() {
    if !sockets_enabled("a_configured_deadline_cannot_be_extended") {
        return;
    }
    let (tmp, project) = grant_home("coder", true);
    let home = tmp.path();
    std::fs::write(
        home.join("config.yaml"),
        "parallel_jobs:\n  targets: [coder]\n  deadline: 1s\n",
    )
    .unwrap();
    let seen = holding_member(home, false);
    let d = dispatch_two(home, &project, Some(Duration::from_secs(4 * 3600))).await;

    let out = d.handle.await.unwrap().unwrap();
    assert_members_ok(home);
    assert_eq!(out.status, PipelineStatus::Stopped);
    assert_eq!(
        *seen.limits.lock().unwrap(),
        Value::Null,
        "the batch deadline replaced the member's own limit"
    );
}

/// A deadline the user configured but that cannot be read must not become "no
/// deadline": nothing is dispatched.
#[tokio::test]
async fn an_unreadable_configured_deadline_refuses_the_dispatch() {
    let (tmp, project) = grant_home("coder", true);
    let home = tmp.path();
    std::fs::write(
        home.join("config.yaml"),
        "parallel_jobs:\n  targets: [coder]\n  deadline: soon\n",
    )
    .unwrap();
    let jobs = [Job {
        description: "one".into(),
        assignee: "coder".into(),
    }];
    let res = dispatch_parallel_jobs(home, &jobs, None, false, &explicit(&project)).await;
    let err = res.err().expect("must be refused").to_string();
    assert!(err.contains("parallel_jobs.deadline"), "{err}");
}
