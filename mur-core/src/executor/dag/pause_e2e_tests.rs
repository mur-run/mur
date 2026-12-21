//! #2492 at the executor: `execute_dag` driven by the real fleet
//! [`halt_signal`] over real sentinel files, against fake members on unix
//! sockets. The helper-level tests in `pause_now_tests.rs` prove the signals;
//! these prove what a run actually does with them — whether a member turn is
//! cancelled, what the run records, and what a resume dispatches again.
//!
//! Every pause or stop is written by the fake member itself while its turn is
//! held, and ordering waits on observed halt-signal polls, never on a timer.
//! Gated behind `MUR_TEST_SOCKETS=1` like the other socket tests.

use super::stop_gaps_tests::{
    Gate, assert_members_ok, canceled_task, delegate, ended_with_usage, fake_member, ok, rpc_err,
    sockets_enabled,
};
use super::*;
use crate::cmd::fleet::control::{
    HaltScope, PAUSE_NOW_MODE, halt_signal, paused_path, poll_count, stopped_path,
};
use crate::run_status::{RunKind, State};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

const FLEET: &str = "dev";
const RUN: &str = "r";
/// Upper bound on any wait a fake member does, so a broken test fails
/// instead of hanging CI.
const CEILING: Duration = Duration::from_secs(20);

type Events = Vec<(String, StepEventKind, Option<String>)>;

/// Write a sentinel by rename, so a poll never reads a half-written file.
fn write_atomic(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, body).unwrap();
    std::fs::rename(&tmp, path).unwrap();
}

/// `mur fleet pause [--now]` for this run, as the operator CLI writes it.
fn pause(home: &Path, now: bool) {
    let mode = if now {
        format!("mode: {PAUSE_NOW_MODE}\n")
    } else {
        String::new()
    };
    write_atomic(
        &paused_path(home, FLEET),
        &format!("run_id: {RUN}\n{mode}requested_at: t\n"),
    );
}

fn resume(home: &Path) {
    let _ = std::fs::remove_file(paused_path(home, FLEET));
}

fn stop(home: &Path) {
    write_atomic(&stopped_path(home, FLEET), "");
}

/// Block until the run's halt signal has been polled `n` more times, so the
/// in-flight watch has certainly seen whatever was written before the call.
/// Panics if that does not happen within [`CEILING`]: the test's ordering
/// did not hold, so it must not go on as if it had.
fn wait_polls(home: &Path, n: usize) {
    let target = poll_count::get(home) + n;
    let deadline = std::time::Instant::now() + CEILING;
    while poll_count::get(home) < target {
        assert!(
            std::time::Instant::now() < deadline,
            "the halt signal was not polled {n} more times within {CEILING:?}"
        );
        std::thread::sleep(POLL_WAIT_STEP);
    }
}

/// How often [`wait_polls`] re-reads the poll counter.
const POLL_WAIT_STEP: Duration = Duration::from_millis(20);

fn completed(req: &serde_json::Value, text: &str) -> Option<serde_json::Value> {
    ok(
        req,
        serde_json::json!({ "id": req["params"]["task_id"], "state": "completed",
            "messages": [{"role":"agent","parts":[{"kind":"text","text":text}]}] }),
    )
}

/// What a fake member was asked to do.
#[derive(Clone, Default)]
struct Calls {
    delegates: Arc<AtomicUsize>,
    cancels: Arc<AtomicUsize>,
}

impl Calls {
    fn delegates(&self) -> usize {
        self.delegates.load(Ordering::SeqCst)
    }
    fn cancels(&self) -> usize {
        self.cancels.load(Ordering::SeqCst)
    }
}

/// A member whose `channel/delegate` runs `turn(attempt)` (0-based), and whose
/// `tasks/cancel` is counted, opens `cancelled`, and is accepted.
fn member<T>(home: &Path, name: &str, calls: &Calls, cancelled: Gate, turn: T)
where
    T: Fn(usize, &serde_json::Value) -> Option<serde_json::Value> + Send + Sync + 'static,
{
    let calls = calls.clone();
    fake_member(home, name, move |method, req| match method {
        "channel/delegate" => turn(calls.delegates.fetch_add(1, Ordering::SeqCst), req),
        "tasks/cancel" => {
            calls.cancels.fetch_add(1, Ordering::SeqCst);
            cancelled.open();
            ok(req, serde_json::json!({}))
        }
        "tasks/get" => ended_with_usage(req),
        _ => ok(req, serde_json::json!({})),
    });
}

fn open_channel(home: &Path) -> String {
    crate::channel_writer::plant_writer_identity(home);
    ChannelService::open(home)
        .unwrap()
        .create_for_workflow("t", mur_channel::service::ChannelOwner::Legacy)
        .unwrap()
        .id
}

fn after(mut step: ProcedureStep, deps: &[&str]) -> ProcedureStep {
    step.depends_on = deps.iter().map(|d| d.to_string()).collect();
    step
}

struct Ran {
    status: PipelineStatus,
    state: Option<State>,
    events: Events,
}

impl Ran {
    /// The last non-`Started` event a step reported.
    fn last(&self, id: &str) -> Option<StepEventKind> {
        self.events
            .iter()
            .filter(|(i, k, _)| i == id && *k != StepEventKind::Started)
            .map(|(_, k, _)| *k)
            .next_back()
    }
    fn started(&self, id: &str) -> bool {
        self.events
            .iter()
            .any(|(i, k, _)| i == id && *k == StepEventKind::Started)
    }
}

/// One fleet iteration: `execute_dag` polling the real fleet halt signal.
async fn run(home: &Path, channel: &str, steps: Vec<ProcedureStep>) -> Ran {
    let (halt, _latch) = halt_signal(
        home,
        FLEET,
        HaltScope {
            run_id: RUN,
            job_id: None,
            pausable: true,
            inner: None,
        },
    );
    let events: Arc<Mutex<Events>> = Arc::default();
    let on_step: Arc<dyn Fn(StepEvent) + Send + Sync> = {
        let events = events.clone();
        Arc::new(move |e: StepEvent| events.lock().unwrap().push((e.id, e.kind, e.error)))
    };
    let out = execute_dag(
        home,
        "t",
        &Procedure {
            variables: vec![],
            steps,
        },
        &DagExecOptions {
            channel_id: Some(channel.to_string()),
            run_id: RUN.into(),
            run_kind: Some(RunKind::Fleet),
            run_label: "l".into(),
            halt: Some(halt),
            on_step: Some(on_step),
            ..DagExecOptions::default()
        },
    )
    .await
    .unwrap();
    assert_members_ok(home);
    let state = crate::run_status::store::load(home, RUN)
        .ok()
        .flatten()
        .map(|r| r.state);
    let events = events.lock().unwrap().clone();
    Ran {
        status: out.status,
        state,
        events,
    }
}

fn alpha_then_beta() -> Vec<ProcedureStep> {
    vec![
        delegate("s1", "alpha"),
        after(delegate("s2", "beta"), &["s1"]),
    ]
}

/// Members for `alpha_then_beta`: alpha's turn writes a graceful pause and
/// holds for two watch polls (every chance to be wrongly cancelled), then
/// completes; beta completes at once.
fn graceful_pause_during_alpha(home: &Path) -> (Calls, Calls) {
    let (a, b) = (Calls::default(), Calls::default());
    let h = home.to_path_buf();
    member(home, "alpha", &a, Gate::default(), move |_, req| {
        pause(&h, false);
        wait_polls(&h, 2);
        completed(req, "alpha finished")
    });
    member(home, "beta", &b, Gate::default(), |_, req| {
        completed(req, "beta finished")
    });
    (a, b)
}

/// A graceful pause lands while a member turn is held: the turn finishes and
/// is kept, nothing is cancelled, the next step is not started, and the run is
/// recorded `Paused`.
#[tokio::test]
async fn a_graceful_pause_lets_the_held_turn_finish_and_starts_nothing_after_it() {
    if !sockets_enabled("a_graceful_pause_lets_the_held_turn_finish") {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path();
    let (a, b) = graceful_pause_during_alpha(home);
    let ch = open_channel(home);

    let paused = run(home, &ch, alpha_then_beta()).await;
    assert_eq!(a.cancels(), 0, "a graceful pause sends no cancel");
    assert_eq!(
        paused.last("s1"),
        Some(StepEventKind::Done),
        "{:?}",
        paused.events
    );
    assert!(
        !paused.started("s2"),
        "next step must not start: {:?}",
        paused.events
    );
    assert_eq!(b.delegates(), 0);
    assert_eq!(paused.status, PipelineStatus::Stopped);
    assert_eq!(paused.state, Some(State::Paused));
}

/// Resuming after that pause runs only the step that never started. Relies on
/// a finished delegation writing its `ToolResult` (#2956), which is what lets
/// the resume cursor see the first step done instead of dispatching it again.
#[tokio::test]
async fn resuming_a_graceful_pause_does_not_repeat_the_finished_turn() {
    if !sockets_enabled("resuming_a_graceful_pause_does_not_repeat") {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path();
    let (a, b) = graceful_pause_during_alpha(home);
    let ch = open_channel(home);

    let paused = run(home, &ch, alpha_then_beta()).await;
    assert_eq!(paused.state, Some(State::Paused));
    resume(home);
    let resumed = run(home, &ch, alpha_then_beta()).await;
    assert_eq!(
        a.delegates(),
        1,
        "the finished turn must not be dispatched again"
    );
    assert_eq!(b.delegates(), 1);
    assert_eq!(
        resumed.last("s2"),
        Some(StepEventKind::Done),
        "{:?}",
        resumed.events
    );
    assert_eq!(resumed.status, PipelineStatus::Success);
    assert_eq!(resumed.state, Some(State::Done));
}

/// A turn that fails on its own while a graceful pause waits for it is a
/// real failure: nothing cancelled it, so it must not read as a pause.
#[tokio::test]
async fn a_turn_failing_on_its_own_during_a_graceful_pause_stays_a_failure() {
    if !sockets_enabled("a_turn_failing_on_its_own_during_a_graceful_pause") {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path().to_path_buf();
    let a = Calls::default();
    let h = home.clone();
    member(&home, "alpha", &a, Gate::default(), move |_, req| {
        pause(&h, false);
        wait_polls(&h, 2);
        rpc_err(req, "member crashed on its own")
    });
    let ch = open_channel(&home);

    let ran = run(&home, &ch, vec![delegate("s1", "alpha")]).await;
    assert_eq!(a.cancels(), 0);
    assert_eq!(
        ran.last("s1"),
        Some(StepEventKind::Failed),
        "{:?}",
        ran.events
    );
    assert_eq!(ran.status, PipelineStatus::Failed, "{:?}", ran.events);
    assert_eq!(ran.state, Some(State::Failed));
}

/// `pause --now` cancels the held turn, the run is resumable, and resume
/// dispatches the interrupted step again.
#[tokio::test]
async fn pause_now_cancels_the_held_turn_and_resume_reruns_it() {
    if !sockets_enabled("pause_now_cancels_the_held_turn") {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path().to_path_buf();
    let a = Calls::default();
    let (h, cancelled) = (home.clone(), Gate::default());
    let held = cancelled.clone();
    member(&home, "alpha", &a, cancelled, move |attempt, req| {
        if attempt == 0 {
            pause(&h, true);
            held.wait();
            canceled_task(req)
        } else {
            completed(req, "alpha finished on resume")
        }
    });
    let ch = open_channel(&home);

    let paused = run(&home, &ch, vec![delegate("s1", "alpha")]).await;
    assert_eq!(a.cancels(), 1, "pause --now must cancel the turn");
    assert_eq!(
        paused.last("s1"),
        Some(StepEventKind::Stopped),
        "{:?}",
        paused.events
    );
    assert_eq!(paused.state, Some(State::Paused));

    resume(&home);
    let resumed = run(&home, &ch, vec![delegate("s1", "alpha")]).await;
    assert_eq!(a.delegates(), 2, "the interrupted step runs again");
    assert_eq!(
        resumed.status,
        PipelineStatus::Success,
        "{:?}",
        resumed.events
    );
}

/// A graceful pause already waiting is upgraded by `pause --now`: the turn it
/// was letting finish is cancelled after all.
#[tokio::test]
async fn upgrading_a_waiting_graceful_pause_to_now_cancels_the_turn() {
    if !sockets_enabled("upgrading_a_waiting_graceful_pause_to_now") {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path().to_path_buf();
    let a = Calls::default();
    let cancels_before_upgrade = Arc::new(AtomicUsize::new(usize::MAX));
    let (h, cancelled, seen) = (
        home.clone(),
        Gate::default(),
        cancels_before_upgrade.clone(),
    );
    let (held, calls) = (cancelled.clone(), a.clone());
    member(&home, "alpha", &a, cancelled, move |_, req| {
        pause(&h, false);
        wait_polls(&h, 2);
        seen.store(calls.cancels(), Ordering::SeqCst);
        pause(&h, true);
        held.wait();
        canceled_task(req)
    });
    let ch = open_channel(&home);

    let ran = run(&home, &ch, vec![delegate("s1", "alpha")]).await;
    assert_eq!(cancels_before_upgrade.load(Ordering::SeqCst), 0);
    assert_eq!(a.cancels(), 1, "the upgrade must cancel the turn");
    assert_eq!(
        ran.last("s1"),
        Some(StepEventKind::Stopped),
        "{:?}",
        ran.events
    );
    assert_eq!(ran.state, Some(State::Paused));
}

/// `pause --now` is decided on alpha's turn; beta's turn, in the same rank,
/// rewrites the sentinel to a graceful pause and then answers with an error
/// before its own watch polls. That error is the pause's doing: the run must
/// be paused, never failed.
#[tokio::test]
async fn a_graceful_rewrite_after_now_does_not_turn_the_cancel_into_a_failure() {
    if !sockets_enabled("a_graceful_rewrite_after_now") {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path().to_path_buf();
    let (a, b) = (Calls::default(), Calls::default());
    let (alpha_cancelled, now_written) = (Gate::default(), Gate::default());
    {
        let (h, held, written) = (home.clone(), alpha_cancelled.clone(), now_written.clone());
        member(
            &home,
            "alpha",
            &a,
            alpha_cancelled.clone(),
            move |_, req| {
                pause(&h, true);
                written.open();
                held.wait();
                canceled_task(req)
            },
        );
    }
    {
        let h = home.clone();
        member(&home, "beta", &b, Gate::default(), move |_, req| {
            now_written.wait();
            alpha_cancelled.wait();
            pause(&h, false);
            rpc_err(req, "turn cancelled")
        });
    }
    let ch = open_channel(&home);

    let ran = run(
        &home,
        &ch,
        vec![delegate("a", "alpha"), delegate("b", "beta")],
    )
    .await;
    assert_eq!(a.cancels(), 1);
    // The step event still reads `Failed` (the step reports the error it got,
    // as on the stop path); the run is what must not treat it as a failure.
    assert_ne!(ran.status, PipelineStatus::Failed, "{:?}", ran.events);
    assert_eq!(ran.state, Some(State::Paused));
}

/// A stop during either pause mode wins: the run is recorded `Stopped`, not
/// left as a resumable `Paused` checkpoint.
#[tokio::test]
async fn a_stop_during_either_pause_mode_wins() {
    if !sockets_enabled("a_stop_during_either_pause_mode_wins") {
        return;
    }
    for now in [false, true] {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().to_path_buf();
        let a = Calls::default();
        let (h, held) = (home.clone(), Gate::default());
        let (h2, cancelled, calls) = (home.clone(), held.clone(), a.clone());
        // The stop lands while the halt is in progress: after a graceful
        // pause was seen (and is waiting the turn out), or from inside the
        // cancel `pause --now` sent, before the run has recorded anything.
        fake_member(&home, "alpha", move |method, req| match method {
            "channel/delegate" => {
                calls.delegates.fetch_add(1, Ordering::SeqCst);
                pause(&h, now);
                if !now {
                    wait_polls(&h, 1);
                    stop(&h);
                }
                held.wait();
                canceled_task(req)
            }
            "tasks/cancel" => {
                calls.cancels.fetch_add(1, Ordering::SeqCst);
                if now {
                    stop(&h2);
                }
                cancelled.open();
                ok(req, serde_json::json!({}))
            }
            "tasks/get" => ended_with_usage(req),
            _ => ok(req, serde_json::json!({})),
        });
        let ch = open_channel(&home);

        let ran = run(&home, &ch, vec![delegate("s1", "alpha")]).await;
        assert_eq!(a.cancels(), 1, "now={now}");
        assert_eq!(ran.status, PipelineStatus::Stopped, "now={now}");
        assert_eq!(
            ran.state,
            Some(State::Stopped),
            "now={now}: {:?}",
            ran.events
        );
    }
}

/// Two turns in one rank: a graceful pause waits for both and starts nothing
/// after them; `pause --now` cancels both.
#[tokio::test]
async fn parallel_turns_all_finish_under_graceful_and_all_cancel_under_now() {
    if !sockets_enabled("parallel_turns_all_finish_under_graceful") {
        return;
    }
    for now in [false, true] {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().to_path_buf();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let both = Gate::default();
        let mut calls = Vec::new();
        for name in ["alpha", "beta"] {
            let c = Calls::default();
            let (h, cancelled) = (home.clone(), Gate::default());
            let (held, in_flight, both) = (cancelled.clone(), in_flight.clone(), both.clone());
            member(&home, name, &c, cancelled, move |_, req| {
                if in_flight.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
                    pause(&h, now);
                    both.open();
                }
                both.wait();
                if now {
                    held.wait();
                    canceled_task(req)
                } else {
                    wait_polls(&h, 2);
                    completed(req, "finished")
                }
            });
            calls.push(c);
        }
        let ch = open_channel(&home);

        let ran = run(
            &home,
            &ch,
            vec![
                delegate("a", "alpha"),
                delegate("b", "beta"),
                after(delegate("c", "alpha"), &["a", "b"]),
            ],
        )
        .await;
        let want = if now {
            StepEventKind::Stopped
        } else {
            StepEventKind::Done
        };
        for (id, c) in ["a", "b"].iter().zip(&calls) {
            assert_eq!(c.cancels(), usize::from(now), "now={now} step {id}");
            assert_eq!(ran.last(id), Some(want), "now={now}: {:?}", ran.events);
        }
        assert!(!ran.started("c"), "now={now}: {:?}", ran.events);
        assert_eq!(ran.state, Some(State::Paused), "now={now}");
    }
}
