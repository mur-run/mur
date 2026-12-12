//! Running-job cancel at the loop level (design §4, §5). The sentinel is
//! written directly, the way `mur fleet cancel` will in a later PR.
//!
//! Needs a fake member on a unix socket, so it is gated behind
//! `MUR_TEST_SOCKETS=1` like the other socket tests.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::cmd::fleet::{control, jobs};
use mur_common::fleet::{Fleet, FleetLoop, FleetStep};

const MARKER: &str = "RESEARCH_DONE";
const RUN: &str = "cancel-run";

fn sockets_enabled() -> bool {
    let on = std::env::var("MUR_TEST_SOCKETS").as_deref() == Ok("1");
    if !on {
        eprintln!("skipping a cancel loop test: set MUR_TEST_SOCKETS=1");
    }
    on
}

/// A one-member fleet `dev` with a marker `done_when`, its channel, and a fake
/// member. `on_turn(n, home)` runs while the member's n-th turn (0-based) is in
/// flight; the turn writes the convergence marker only when `marker_on(n)`.
fn fixture(
    on_turn: impl Fn(usize, &Path) + Send + 'static,
    marker_on: impl Fn(usize) -> bool + Send + 'static,
) -> (tempfile::TempDir, PathBuf, Arc<AtomicUsize>) {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().to_path_buf();
    let fleet = Fleet {
        name: "dev".into(),
        display_name: String::new(),
        goal: "research question".into(),
        router: None,
        members: vec!["member".into()],
        team_id: None,
        channel_id: "fleet-dev".into(),
        procedure: vec![FleetStep {
            id: "s1".into(),
            member: "member".into(),
            task: String::new(),
            depends_on: vec![],
        }],
        rules: vec![],
        skills: vec![],
        loop_cfg: Some(FleetLoop {
            done_when: format!("marker:{MARKER}"),
            min_synthesis_chars: None,
            ..serde_yaml::from_str("{}").unwrap()
        }),
        parallel: None,
        hitl: None,
        requires_programs: vec![],
        limits: None,
        needs: vec![],
    };
    crate::cmd::fleet::store::save_fleet(&home, &fleet).unwrap();
    mur_channel::ChannelService::open(&home)
        .unwrap()
        .create_for_fleet(
            "dev",
            "mur",
            &["member".into()],
            mur_channel::service::ChannelOwner::Legacy,
        )
        .unwrap();
    let sock = home.join("m.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let agent_dir = home.join("agents").join("member");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("running.lock"),
        serde_json::json!({
            "schema": 1, "uuid": "u", "name": "member", "pid": 1, "ppid": 1,
            "started_at": "t", "binary_version": "test", "proto_version": mur_common::build::A2A_PROTO_VERSION,
            "transports": { "stdio": true, "unix_socket": sock.to_str().unwrap() },
            "card_digest": "d", "capabilities": [],
        })
        .to_string(),
    )
    .unwrap();
    let turns = Arc::new(AtomicUsize::new(0));
    let seen = turns.clone();
    let member_home = home.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { break };
            let mut w = conn.try_clone().unwrap();
            let mut line = String::new();
            if BufReader::new(conn).read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
            let mut text = "findings".to_string();
            if req["method"] == "channel/delegate" {
                let n = seen.fetch_add(1, Ordering::SeqCst);
                if marker_on(n) {
                    text = format!("findings\n{MARKER}");
                }
                mur_channel::ChannelService::open(&member_home)
                    .unwrap()
                    .append(
                        "fleet-dev",
                        ChannelActor::Agent {
                            id: "member".into(),
                        },
                        mur_common::channel::EventKind::Message,
                        serde_json::json!({ "text": text }),
                        None,
                    )
                    .unwrap();
                on_turn(n, &member_home);
            }
            let task = serde_json::json!({
                "id": req["params"]["task_id"],
                "status": { "state": "completed" },
                "messages": [{ "role": "agent", "parts": [{ "kind": "text", "text": text }] }],
            });
            let reply = serde_json::json!({"jsonrpc":"2.0","id":req["id"],"result":task});
            let _ = writeln!(w, "{reply}");
        }
    });
    (tmp, home, turns)
}

fn run(home: &Path, max: u32) -> impl std::future::Future<Output = (LoopStop, u32, f64)> {
    let home = home.to_path_buf();
    async move {
        run_guarded(
            &home,
            "dev",
            Some(max),
            None,
            None,
            Some(RUN.into()),
            None,
            None,
        )
        .await
        .unwrap()
    }
}

fn job_notes(home: &Path) -> Vec<super::job_events::FleetJobEnvelope> {
    mur_channel::ChannelService::open(home)
        .unwrap()
        .load_events("fleet-dev")
        .unwrap()
        .iter()
        .filter(|e| e.kind == mur_common::channel::EventKind::Note)
        .filter_map(|e| match super::job_events::classify_job_note(&e.payload) {
            super::job_events::JobNoteClassification::FleetJob(env) => Some(env),
            _ => None,
        })
        .collect()
}

fn job(home: &Path, id: &str) -> mur_common::fleet::Job {
    jobs::list_jobs_raw(home, "dev")
        .unwrap()
        .into_iter()
        .find(|j| j.id == id)
        .expect("job exists")
}

/// Cancel the first job while its turn is in flight. The loop records it
/// `Canceled`, counts the iteration, and runs the NEXT queued job under a
/// different iteration run id (finding 6), which converges.
#[tokio::test]
async fn cancelling_a_running_job_ends_it_canceled_and_the_next_job_runs() {
    if !sockets_enabled() {
        return;
    }
    let first_id = Arc::new(std::sync::Mutex::new(String::new()));
    let id_for_member = first_id.clone();
    let (_tmp, home, _turns) = fixture(
        move |n, home| {
            if n == 0 {
                let id = id_for_member.lock().unwrap().clone();
                control::request_cancel(home, "dev", &id).unwrap();
            }
        },
        |n| n >= 1,
    );
    let first = jobs::enqueue_job(&home, "dev", "first", "cli").unwrap();
    let second = jobs::enqueue_job(&home, "dev", "second", "cli").unwrap();
    *first_id.lock().unwrap() = first.id.clone();

    let (stop, iterations, _spent) = run(&home, 4).await;
    assert_eq!(
        stop,
        LoopStop::Converged,
        "the second job converges the run"
    );
    assert_eq!(iterations, 2, "the cancelled iteration is counted");

    let c = job(&home, &first.id);
    assert_eq!(c.status, mur_common::fleet::JobStatus::Canceled);
    assert_eq!(c.error.as_deref(), Some(super::cancel::CANCEL_JOB_ERROR));
    assert_eq!(c.run_id.as_deref(), Some("cancel-run-0"));
    let d = job(&home, &second.id);
    assert_eq!(d.status, mur_common::fleet::JobStatus::Done);
    assert_eq!(
        d.run_id.as_deref(),
        Some("cancel-run-1"),
        "the next job runs under a different iteration run id"
    );
    assert!(
        !control::canceled_path(&home, "dev", &first.id).exists(),
        "the satisfied sentinel is removed"
    );

    let notes = job_notes(&home);
    assert_eq!(notes.len(), 1, "exactly one job_canceled note");
    assert!(matches!(
        &notes[0].payload,
        super::job_events::FleetJobPayload::JobCanceled { job_id, iteration: 1, .. } if *job_id == first.id
    ));
    // The note is invisible to the fleet-run fold, and no terminal channel
    // state names the cancelled job as canceled-in-channel.
    let events = mur_channel::ChannelService::open(&home)
        .unwrap()
        .load_events("fleet-dev")
        .unwrap();
    assert!(events.iter().all(|e| {
        super::pause_events::classify_note_payload(&e.payload)
            != super::pause_events::NoteClassification::Malformed
    }));
}

/// A sentinel naming a job that already finished must not cancel the next one,
/// and is removed when that next job is claimed.
#[tokio::test]
async fn a_stale_sentinel_for_another_job_neither_cancels_nor_survives_the_claim() {
    if !sockets_enabled() {
        return;
    }
    let (_tmp, home, _turns) = fixture(|_, _| {}, |_| true);
    let queued = jobs::enqueue_job(&home, "dev", "only", "cli").unwrap();
    control::request_cancel(&home, "dev", "job-long-gone").unwrap();

    let (stop, _, _) = run(&home, 3).await;
    assert_eq!(stop, LoopStop::Converged);
    assert_eq!(
        job(&home, &queued.id).status,
        mur_common::fleet::JobStatus::Done
    );
    assert!(
        !control::canceled_path(&home, "dev", "job-long-gone").exists(),
        "swept at claim"
    );
    assert!(job_notes(&home).is_empty());
}

/// Cancel and pause together: cancel wins, the job is `Canceled`, and no
/// checkpoint is written for it.
#[tokio::test]
async fn cancel_outranks_pause_and_writes_no_checkpoint() {
    if !sockets_enabled() {
        return;
    }
    let first_id = Arc::new(std::sync::Mutex::new(String::new()));
    let id_for_member = first_id.clone();
    let (_tmp, home, _turns) = fixture(
        move |n, home| {
            if n == 0 {
                std::fs::write(
                    control::paused_path(home, "dev"),
                    format!("run_id: {RUN}\nrequested_at: t\n"),
                )
                .unwrap();
                let id = id_for_member.lock().unwrap().clone();
                control::request_cancel(home, "dev", &id).unwrap();
            }
        },
        |n| n >= 1,
    );
    let first = jobs::enqueue_job(&home, "dev", "first", "cli").unwrap();
    *first_id.lock().unwrap() = first.id.clone();

    // The pause sentinel stays, so the next between-iterations check pauses the
    // run: that is correct. What matters is the job and the checkpoint.
    let (stop, _, _) = run(&home, 3).await;
    assert_eq!(
        stop,
        LoopStop::Paused,
        "the pause that is still pending is honored next"
    );
    assert_eq!(
        job(&home, &first.id).status,
        mur_common::fleet::JobStatus::Canceled
    );
    let cp = checkpoint::load(&home, "dev", RUN)
        .unwrap()
        .expect("between-iterations pause");
    assert_eq!(
        cp.job_id, None,
        "the checkpoint belongs to the pause between iterations, not to the cancelled job"
    );
    assert!(cp.procedure.is_empty());
}

/// `.stopped` set as well: the existing stopped branch wins and the run ends
/// Stopped, with the job `Canceled` by the kill-switch wording.
#[tokio::test]
async fn stop_outranks_cancel() {
    if !sockets_enabled() {
        return;
    }
    let first_id = Arc::new(std::sync::Mutex::new(String::new()));
    let id_for_member = first_id.clone();
    let (_tmp, home, _turns) = fixture(
        move |n, home| {
            if n == 0 {
                let id = id_for_member.lock().unwrap().clone();
                control::request_cancel(home, "dev", &id).unwrap();
                control::cmd_fleet_stop(home, "dev").unwrap();
            }
        },
        |_| false,
    );
    let first = jobs::enqueue_job(&home, "dev", "first", "cli").unwrap();
    *first_id.lock().unwrap() = first.id.clone();

    let (stop, _, _) = run(&home, 3).await;
    assert_eq!(stop, LoopStop::Stopped);
    let j = job(&home, &first.id);
    assert_eq!(j.status, mur_common::fleet::JobStatus::Canceled);
    assert_eq!(j.error.as_deref(), Some("stopped by `mur fleet stop`"));
    assert!(
        job_notes(&home).is_empty(),
        "a stop is not an operator cancel"
    );
}
