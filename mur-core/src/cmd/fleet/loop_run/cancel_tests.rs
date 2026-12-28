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

/// Every socket test here runs the loop, which signs channel notes under the
/// process-wide `MUR_CHANNEL_REQUIRE_SIG`. A test that sets it (the resume
/// signature tests) would refuse these notes mid-run, so hold the env lock
/// with it unset for the whole test.
fn quiet_env() -> mur_common::test_env::EnvGuard {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var(REQUIRE_SIG_ENV);
    envg
}

const REQUIRE_SIG_ENV: &str = "MUR_CHANNEL_REQUIRE_SIG";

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
    on_turn: impl Fn(usize, &Path) + Send + Sync + 'static,
    marker_on: impl Fn(usize) -> bool + Send + Sync + 'static,
) -> (tempfile::TempDir, PathBuf, Arc<AtomicUsize>) {
    fixture_with(on_turn, marker_on, Member::default())
}

/// How the fake member behaves beyond the default.
#[derive(Default, Clone, Copy)]
struct Member {
    /// Answer `tasks/cancel` with a JSON-RPC error, as a member that cannot
    /// abort its turn would.
    refuse_cancel: bool,
    /// Tokens the first turn reports as usage (0 = no usage reported).
    turn0_tokens: u64,
    /// A second step `s2` after `s1`, so a cancel can land on a later turn
    /// of the same iteration once the first turn's usage is already in.
    two_steps: bool,
    /// With `two_steps`: `s2` does not depend on `s1`, so both turns are in
    /// flight at once.
    parallel: bool,
    /// This turn (0-based) stays open until `tasks/cancel` arrives.
    hold_turn: Option<usize>,
    /// Runs when `tasks/cancel` arrives, before the member answers it (with
    /// an ack, a refusal, or nothing): the moment just after the executor
    /// decided its halt reason.
    on_cancel: Option<fn(&Path)>,
    /// Never answer `tasks/cancel` (drop the connection) and keep the held
    /// turn open: a member that ignores the cancel outright.
    ignore_cancel: bool,
}

/// As [`fixture`], with the member shaped by `member`.
fn fixture_with(
    on_turn: impl Fn(usize, &Path) + Send + Sync + 'static,
    marker_on: impl Fn(usize) -> bool + Send + Sync + 'static,
    member: Member,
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
        procedure: std::iter::once(FleetStep {
            id: "s1".into(),
            member: "member".into(),
            task: String::new(),
            depends_on: vec![],
            on_failure: Default::default(),
        })
        .chain(member.two_steps.then(|| FleetStep {
            id: "s2".into(),
            member: "member".into(),
            task: String::new(),
            depends_on: if member.parallel {
                vec![]
            } else {
                vec!["s1".into()]
            },
            on_failure: Default::default(),
        }))
        .collect(),
        rules: vec![],
        skills: vec![],
        loop_cfg: Some(FleetLoop {
            done_when: format!("marker:{MARKER}"),
            min_synthesis_chars: None,
            max_unsourced_reports: None,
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
    let (on_turn, marker_on) = (Arc::new(on_turn), Arc::new(marker_on));
    // A refusing member holds turn 0 open until `tasks/cancel` arrives, so
    // the cancel reaches it mid-turn (step level, not the rank boundary).
    let Member {
        refuse_cancel,
        turn0_tokens,
        hold_turn,
        on_cancel,
        ignore_cancel,
        ..
    } = member;
    let cancel_seen = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { break };
            let (seen, member_home, on_turn, marker_on, cancel_seen) = (
                seen.clone(),
                member_home.clone(),
                on_turn.clone(),
                marker_on.clone(),
                cancel_seen.clone(),
            );
            std::thread::spawn(move || {
                let mut w = conn.try_clone().unwrap();
                let mut line = String::new();
                if BufReader::new(conn).read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                let (lock, cv) = &*cancel_seen;
                let method = req["method"].as_str().unwrap_or("");
                if method == "tasks/cancel" {
                    if let Some(f) = on_cancel {
                        f(&member_home);
                    }
                    if ignore_cancel {
                        return;
                    }
                }
                let reply = match method {
                    "tasks/cancel" if refuse_cancel => {
                        *lock.lock().unwrap() = true;
                        cv.notify_all();
                        serde_json::json!({"jsonrpc":"2.0","id":req["id"],
                            "error":{"code":-32001,"message":"cannot cancel"}})
                    }
                    // Late-usage recovery after the refusal: "no record of the
                    // turn" ends it at once instead of polling for usage.
                    "tasks/get" if refuse_cancel => serde_json::json!({"jsonrpc":"2.0",
                        "id":req["id"],"error":{"code":-32000,"message":"task not found"}}),
                    "tasks/cancel" => {
                        *lock.lock().unwrap() = true;
                        cv.notify_all();
                        completed(&req, "cancelled")
                    }
                    "channel/delegate" => {
                        let n = seen.fetch_add(1, Ordering::SeqCst);
                        let text = if marker_on(n) {
                            format!("findings\n{MARKER}")
                        } else {
                            "findings".to_string()
                        };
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
                        let turn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            on_turn(n, &member_home)
                        }));
                        if turn.is_err() {
                            record_member_failure(
                                &member_home,
                                format!("turn {n}: on_turn panicked"),
                            );
                        }
                        if (refuse_cancel && n == 0) || hold_turn == Some(n) {
                            let g = lock.lock().unwrap();
                            let (_g, waited) =
                                cv.wait_timeout_while(g, HOLD_CEILING, |c| !*c).unwrap();
                            // A member that ignores the cancel is expected to
                            // sit out the whole hold; any other must see one.
                            if waited.timed_out() && !ignore_cancel {
                                record_member_failure(
                                    &member_home,
                                    format!("turn {n}: no tasks/cancel within {HOLD_CEILING:?}"),
                                );
                            }
                        }
                        let mut reply = completed(&req, &text);
                        if n == 0 && turn0_tokens > 0 {
                            reply["result"]["usage"] = serde_json::json!({
                                "input_tokens": turn0_tokens,
                                "output_tokens": turn0_tokens,
                            });
                        }
                        reply
                    }
                    _ => completed(&req, "findings"),
                };
                let _ = writeln!(w, "{reply}");
            });
        }
    });
    (tmp, home, turns)
}

/// How long a held turn waits for `tasks/cancel` before giving up, so a
/// broken test fails instead of hanging CI.
const HOLD_CEILING: std::time::Duration = std::time::Duration::from_secs(20);

/// Failures inside the fake member's threads, keyed by the test's home. A
/// panic or a missed cancel there would otherwise only change what the
/// member answers, and the test could pass down a path its name does not
/// claim; [`assert_member_ok`] fails the test on them instead.
static MEMBER_FAILURES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, Vec<String>>>,
> = std::sync::LazyLock::new(Default::default);

fn record_member_failure(home: &Path, what: String) {
    MEMBER_FAILURES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(home.to_path_buf())
        .or_default()
        .push(what);
}

/// Fail the test if the fake member under `home` recorded a failure.
fn assert_member_ok(home: &Path) {
    let failures = MEMBER_FAILURES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(home)
        .unwrap_or_default();
    assert!(failures.is_empty(), "the fake member failed: {failures:?}");
}

/// A `completed` task reply carrying `text`.
fn completed(req: &serde_json::Value, text: &str) -> serde_json::Value {
    let task = serde_json::json!({
        "id": req["params"]["task_id"],
        "status": { "state": "completed" },
        "messages": [{ "role": "agent", "parts": [{ "kind": "text", "text": text }] }],
    });
    serde_json::json!({"jsonrpc":"2.0","id":req["id"],"result":task})
}

fn run(home: &Path, max: u32) -> impl std::future::Future<Output = (LoopStop, u32, f64)> {
    let home = home.to_path_buf();
    async move {
        let out = run_guarded(
            &home,
            "dev",
            Some(max),
            None,
            None,
            Some(RUN.into()),
            None,
            None,
        )
        .await;
        assert_member_ok(&home);
        out.unwrap()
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
    let _env = quiet_env();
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
    let _env = quiet_env();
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
    let _env = quiet_env();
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
    let _env = quiet_env();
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

/// The member refuses `tasks/cancel`: its turn may still be billing, so the
/// iteration must NOT be recorded as a clean cancel. The job ends `Failed`
/// (not `Canceled`), no `job_canceled` note is written, and the satisfied
/// sentinel is still removed.
#[tokio::test]
async fn a_member_that_refuses_the_cancel_fails_the_job_instead_of_cancelling_it() {
    if !sockets_enabled() {
        return;
    }
    let _env = quiet_env();
    let first_id = Arc::new(std::sync::Mutex::new(String::new()));
    let id_for_member = first_id.clone();
    let (_tmp, home, _turns) = fixture_with(
        move |n, home| {
            if n == 0 {
                let id = id_for_member.lock().unwrap().clone();
                control::request_cancel(home, "dev", &id).unwrap();
            }
        },
        // Converge on any later turn: if the loop wrongly carried on past the
        // refused cancel, the run ends Converged and the assertion says so
        // instead of running to the deadline.
        |n| n >= 1,
        Member {
            refuse_cancel: true,
            ..Member::default()
        },
    );
    let first = jobs::enqueue_job(&home, "dev", "first", "cli").unwrap();
    *first_id.lock().unwrap() = first.id.clone();

    let (stop, iterations, _) = run(&home, 3).await;
    assert_eq!(stop, LoopStop::IterationFailed);
    assert_eq!(iterations, 1);
    assert_eq!(
        job(&home, &first.id).status,
        mur_common::fleet::JobStatus::Failed
    );
    assert!(job_notes(&home).is_empty(), "no clean cancel was recorded");
    assert!(!control::canceled_path(&home, "dev", &first.id).exists());
}

/// The cancelled iteration's spend is real money: it is added to the run
/// total and carried on the `job_canceled` note, not dropped with the job.
///
/// Two steps, so the timing is deterministic: `s1` (turn 0) replies with
/// usage, and the cancel is written during `s2` (turn 1). Whether the step
/// watcher or the rank boundary then catches it, `s1`'s usage is already
/// metered. Turns 2 and 3 are the next job, which converges.
#[tokio::test]
async fn a_cancelled_iteration_still_charges_what_its_turn_spent() {
    if !sockets_enabled() {
        return;
    }
    let _env = quiet_env();
    let first_id = Arc::new(std::sync::Mutex::new(String::new()));
    let id_for_member = first_id.clone();
    let (_tmp, home, _turns) = fixture_with(
        move |n, home| {
            if n == 1 {
                let id = id_for_member.lock().unwrap().clone();
                control::request_cancel(home, "dev", &id).unwrap();
            }
        },
        |n| n >= 2,
        Member {
            turn0_tokens: 10_000,
            two_steps: true,
            ..Member::default()
        },
    );
    let first = jobs::enqueue_job(&home, "dev", "first", "cli").unwrap();
    jobs::enqueue_job(&home, "dev", "second", "cli").unwrap();
    *first_id.lock().unwrap() = first.id.clone();

    let (stop, iterations, spent) = run(&home, 4).await;
    assert_eq!(stop, LoopStop::Converged);
    assert_eq!(iterations, 2);
    assert_eq!(
        job(&home, &first.id).status,
        mur_common::fleet::JobStatus::Canceled
    );

    let notes = job_notes(&home);
    let [note] = notes.as_slice() else {
        panic!("exactly one job_canceled note, got {}", notes.len())
    };
    let super::job_events::FleetJobPayload::JobCanceled { spent_usd, .. } = &note.payload;
    assert!(*spent_usd > 0.0, "the cancelled turn's usage is charged");
    assert!(
        spent > *spent_usd,
        "the run total carries the cancelled iteration and the next one \
         (total {spent}, cancelled iteration {spent_usd})"
    );
}

/// The cancel path shares the stuck clock's bookkeeping with the normal
/// tail: a member event since `last_seq` resets the clock, a system-only
/// tail (the loop's own `job_canceled` note) does not, and `last_seq`
/// always moves to the channel tail.
#[test]
fn the_stuck_clock_resets_only_on_member_progress() {
    use super::clock::Stopwatch;
    use std::time::Duration;

    let tmp = tempfile::tempdir().unwrap();
    let svc = mur_channel::ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_workflow("t", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    let append = |actor: ChannelActor| {
        svc.append(
            &ch.id,
            actor,
            mur_common::channel::EventKind::Note,
            serde_json::json!({ "text": "x" }),
            None,
        )
        .unwrap()
    };
    let old = Duration::from_secs(3600);

    // System-only events since `last_seq`: no progress, the clock keeps its age.
    let mut last_seq = 0;
    let mut clock = Stopwatch::resumed(old);
    append(ChannelActor::System);
    let tail = append(ChannelActor::System).seq;
    super::cancel::advance_stuck_clock(&svc, &ch.id, &mut last_seq, &mut clock).unwrap();
    assert_eq!(last_seq, tail, "last_seq moves to the tail either way");
    assert!(
        clock.elapsed() >= old,
        "no member event: the clock is not reset"
    );

    // A member event since `last_seq`: progress, the clock restarts.
    let tail = append(ChannelActor::Agent {
        id: "member".into(),
    })
    .seq;
    super::cancel::advance_stuck_clock(&svc, &ch.id, &mut last_seq, &mut clock).unwrap();
    assert_eq!(last_seq, tail);
    assert!(clock.elapsed() < old, "a member event resets the clock");
}

/// Design §4 finding 4: a procedure too large to checkpoint makes the pause
/// half refused, never the cancel. The job text is the goal every step carries,
/// so a job over the checkpoint limit plans an unpausable iteration.
#[tokio::test]
async fn cancel_still_cancels_when_the_iteration_is_not_pausable() {
    if !sockets_enabled() {
        return;
    }
    let _env = quiet_env();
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
    let huge = "x".repeat(super::checkpoint::CHECKPOINT_PROCEDURE_MAX_BYTES + 1);
    let first = jobs::enqueue_job(&home, "dev", &huge, "cli").unwrap();
    jobs::enqueue_job(&home, "dev", "second", "cli").unwrap();
    *first_id.lock().unwrap() = first.id.clone();

    let (stop, iterations, _) = run(&home, 4).await;
    assert_eq!(
        stop,
        LoopStop::Converged,
        "the second job converges the run"
    );
    assert_eq!(iterations, 2, "the cancelled iteration is counted");
    let c = job(&home, &first.id);
    assert_eq!(c.status, mur_common::fleet::JobStatus::Canceled);
    assert_eq!(c.error.as_deref(), Some(super::cancel::CANCEL_JOB_ERROR));
    assert!(
        !control::canceled_path(&home, "dev", &first.id).exists(),
        "the satisfied sentinel is removed"
    );
    assert_eq!(job_notes(&home).len(), 1, "exactly one job_canceled note");
}

/// Design §7: a `job_canceled` note is invisible to resume. Cancel job 1 in
/// iteration 1, pause job 2 mid-turn in iteration 2, then resume: the run
/// re-enters iteration 2 with job 2, converges, and counts nothing twice.
#[tokio::test]
async fn a_resume_across_a_cancelled_iteration_is_unaffected() {
    if !sockets_enabled() {
        return;
    }
    let _env = quiet_env();
    let first_id = Arc::new(std::sync::Mutex::new(String::new()));
    let id_for_member = first_id.clone();
    let (_tmp, home, turns) = fixture_with(
        move |n, home| match n {
            0 => {
                let id = id_for_member.lock().unwrap().clone();
                control::request_cancel(home, "dev", &id).unwrap();
            }
            // `--now`: a plain pause waits for the turn, and turn 1 is held
            // open until a cancel reaches it.
            1 => std::fs::write(
                control::paused_path(home, "dev"),
                format!(
                    "run_id: {RUN}\nmode: {}\nrequested_at: t\n",
                    control::PAUSE_NOW_MODE
                ),
            )
            .unwrap(),
            _ => {}
        },
        |n| n >= 2,
        // Hold turn 1 open so the pause lands mid-turn and cancels it: a
        // turn that completed would be recorded done and skipped on resume.
        Member {
            hold_turn: Some(1),
            ..Default::default()
        },
    );
    let first = jobs::enqueue_job(&home, "dev", "first", "cli").unwrap();
    let second = jobs::enqueue_job(&home, "dev", "second", "cli").unwrap();
    *first_id.lock().unwrap() = first.id.clone();

    let (stop, iterations, _) = run(&home, 5).await;
    assert_eq!(stop, LoopStop::Paused, "the pause lands in iteration 2");
    assert_eq!(iterations, 1, "only the cancelled iteration completed");
    let cp = checkpoint::load(&home, "dev", RUN)
        .unwrap()
        .expect("mid-iteration checkpoint");
    assert_eq!(cp.iteration, 1);
    assert_eq!(cp.iteration_run_id, format!("{RUN}-1"));
    assert_eq!(cp.job_id.as_deref(), Some(second.id.as_str()));

    let cp = super::resume::admit(&home, "dev").expect("resumable past a job_canceled note");
    let from = super::resume::resume_from(&cp, None, true).unwrap();
    assert_eq!(from.iteration, 1);
    let (stop, iterations, _) = run_guarded_from(&home, "dev", None, None, Some(from))
        .await
        .unwrap();
    assert_eq!(stop, LoopStop::Converged, "the resumed run finishes");
    assert_eq!(iterations, 2, "no iteration counted twice or skipped");
    assert_eq!(
        turns.load(Ordering::SeqCst),
        3,
        "cancelled, paused, resumed"
    );

    assert_eq!(
        job(&home, &first.id).status,
        mur_common::fleet::JobStatus::Canceled,
        "the resume leaves the cancelled job alone"
    );
    let d = job(&home, &second.id);
    assert_eq!(d.status, mur_common::fleet::JobStatus::Done);
    assert_eq!(d.run_id.as_deref(), Some(format!("{RUN}-1").as_str()));
    assert_eq!(
        job_notes(&home).len(),
        1,
        "the resume writes no second job_canceled"
    );
    let rec = crate::run_status::store::load(&home, RUN).unwrap().unwrap();
    assert_eq!(rec.state, crate::run_status::State::Done);
}

/// The review's race cases, on this file's fixture.
#[path = "cancel_race_tests.rs"]
mod race;

/// `mur fleet stop` during either pause mode, at the loop level (#2948 review).
#[path = "stop_during_pause_tests.rs"]
mod stop_during_pause;
