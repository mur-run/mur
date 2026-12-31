//! `done_when: queue-empty` and a run given its own goal: the queue does not
//! hold that goal, so an empty queue must not end the run before it is done.
//! Fake member on a unix socket, so gated behind `MUR_TEST_SOCKETS=1` like the
//! other socket tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::budget_stop_tests::{CHANNEL, MEMBER, home, serve, sockets_enabled, turn_cost};
use super::*;
use crate::cmd::fleet::{control, jobs};
use crate::executor::dag::STOP_POLL_INTERVAL;

const RUN: &str = "goal-run";
const GOAL: &str = "this run's own goal";

fn queue_fed_home(model: &str) -> tempfile::TempDir {
    let dir = home(model, model);
    let fleet: Fleet = serde_yaml::from_str(&format!(
        "name: dev\nchannel_id: {CHANNEL}\nmembers: [{MEMBER}]\ngoal: standing goal\n\
         loop:\n  done_when: queue-empty\n"
    ))
    .unwrap();
    store::save_fleet(dir.path(), &fleet).unwrap();
    dir
}

fn quiet_env() -> mur_common::test_env::EnvGuard {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_FLEET_COST_PER_1K");
    envg.unset_var("MUR_CHANNEL_REQUIRE_SIG");
    envg
}

async fn run(home: &Path, goal: Option<&str>) -> (LoopStop, u32) {
    let (stop, iterations, _) = run_guarded(
        home,
        "dev",
        None,
        None,
        None,
        Some(RUN.into()),
        goal.map(str::to_string),
        None,
    )
    .await
    .unwrap();
    (stop, iterations)
}

#[tokio::test]
async fn the_runs_own_goal_is_done_once_after_the_queued_job() {
    if !sockets_enabled("the_runs_own_goal_is_done_once") {
        return;
    }
    let _env = quiet_env();
    let dir = queue_fed_home("sub");
    let home = dir.path();
    jobs::enqueue_job(home, "dev", "the job", "cli").unwrap();
    let member = serve(home, MEMBER, "done", None, || {});

    assert_eq!(run(home, Some(GOAL)).await, (LoopStop::QueueDrained, 2));

    assert_eq!(member.load(Ordering::SeqCst), 2, "one turn each");
    let job = &jobs::list_jobs_raw(home, "dev").unwrap()[0];
    assert_eq!(
        job.run_id.as_deref(),
        Some("goal-run-0"),
        "the job is first"
    );
    let (progress, _) = crate::cmd::fleet::progress::load(home, "dev").unwrap();
    let last = &progress.steps[0].desc;
    assert!(last.contains(GOAL), "then the goal, not: {last}");
}

/// The next iteration never starts, so its estimated cost must not turn a run
/// that did its work into a failed one.
#[tokio::test]
async fn a_goal_that_spends_most_of_the_cap_still_ends_as_done() {
    if !sockets_enabled("a_goal_that_spends_most_of_the_cap") {
        return;
    }
    let _env = quiet_env();
    let dir = queue_fed_home("api");
    let home = dir.path();
    let _member = serve(home, MEMBER, "done", None, || {});

    let (goal, run) = (Some(GOAL.into()), Some(RUN.into()));
    let cap = Some(turn_cost() * 1.5);
    let (stop, iterations, _) = run_guarded(home, "dev", None, None, cap, run, goal, None)
        .await
        .unwrap();
    assert_eq!((stop, iterations), (LoopStop::QueueDrained, 1));
    let rec = crate::run_status::store::load(home, RUN).unwrap().unwrap();
    assert_eq!(rec.state, crate::run_status::State::Done);
}

fn request_pause(home: &Path, now: bool) {
    let mode = if now { control::PAUSE_NOW_MODE } else { "" };
    let request = format!("run_id: {RUN}\nmode: {mode}\nrequested_at: t\n");
    std::fs::write(control::paused_path(home, "dev"), request).unwrap();
}

async fn resume_run(home: &Path, cp: &checkpoint::Checkpoint) -> (LoopStop, u32) {
    let from = resume::resume_from(cp, None, true).unwrap();
    let (stop, iterations, _) =
        run_guarded_from(home, "dev", cp.goal_override.clone(), None, Some(from))
            .await
            .unwrap();
    (stop, iterations)
}

/// Two turns: a queued job then the goal, or the goal then a job its turn
/// queues. Wherever the pause lands, the resumed run does each of them once.
#[tokio::test]
async fn a_resume_neither_drops_nor_repeats_the_goal() {
    if !sockets_enabled("a_resume_neither_drops_nor_repeats_the_goal") {
        return;
    }
    let _env = quiet_env();
    // Is the job queued first? Which turn is paused, and is it cancelled? Is
    // the goal still to do then? How many turns does the member get in all?
    for (job_first, paused_turn, now, goal_left, turns) in [
        (true, 0, false, true, 2),
        (false, 0, false, true, 2),
        (false, 0, true, true, 3),
        (false, 1, false, false, 2),
    ] {
        let case = format!("job_first={job_first} paused_turn={paused_turn} now={now}");
        let dir = queue_fed_home("sub");
        let home = dir.path().to_path_buf();
        if job_first {
            jobs::enqueue_job(&home, "dev", "the job", "cli").unwrap();
        }
        let (at, turn) = (home.clone(), Arc::new(AtomicUsize::new(0)));
        let member = serve(&home, MEMBER, "done", None, move || {
            let n = turn.fetch_add(1, Ordering::SeqCst);
            if n == 0 && !job_first {
                jobs::enqueue_job(&at, "dev", "a later job", "cli").unwrap();
            }
            if n == paused_turn {
                request_pause(&at, now);
                if now {
                    // Still out when the loop next looks, so it is cancelled.
                    std::thread::sleep(STOP_POLL_INTERVAL * 2);
                }
            }
        });

        assert_eq!(run(&home, Some(GOAL)).await.0, LoopStop::Paused, "{case}");
        let cp = resume::admit(&home, "dev").expect("resumable");
        assert_eq!(cp.goal_override.is_some(), goal_left, "{case}");

        let end = resume_run(&home, &cp).await;
        assert_eq!(end, (LoopStop::QueueDrained, 2), "{case}");
        assert_eq!(member.load(Ordering::SeqCst), turns, "{case}");
    }
}

/// A run whose first job was paused while the member worked on it, and that
/// job settled some other way before the resume. Returns the member's turns.
async fn paused_then_settled(
    home: &Path,
    goal: Option<&str>,
) -> (Arc<AtomicUsize>, checkpoint::Checkpoint) {
    jobs::enqueue_job(home, "dev", "the job", "cli").unwrap();
    let (at, turn) = (home.to_path_buf(), AtomicUsize::new(0));
    let member = serve(home, MEMBER, "done", None, move || {
        if turn.fetch_add(1, Ordering::SeqCst) == 0 {
            request_pause(&at, false);
        }
    });
    assert_eq!(run(home, goal).await.0, LoopStop::Paused);
    let mut job = jobs::list_jobs_raw(home, "dev").unwrap().remove(0);
    job.status = JobStatus::Canceled;
    jobs::save_job(home, "dev", &job).unwrap();
    (member, resume::admit(home, "dev").expect("resumable"))
}

/// The checkpoint's plan belongs to the job it names. Once that job is settled,
/// running the plan would count as doing the goal.
#[tokio::test]
async fn a_job_settled_during_the_pause_does_not_stand_in_for_the_goal() {
    if !sockets_enabled("a_job_settled_during_the_pause") {
        return;
    }
    let _env = quiet_env();
    let dir = queue_fed_home("sub");
    let home = dir.path();
    let (member, cp) = paused_then_settled(home, Some(GOAL)).await;

    assert_eq!(resume_run(home, &cp).await, (LoopStop::QueueDrained, 2));
    assert_eq!(member.load(Ordering::SeqCst), 2, "the job, then the goal");
    let (progress, _) = crate::cmd::fleet::progress::load(home, "dev").unwrap();
    let last = &progress.steps[0].desc;
    assert!(last.contains(GOAL), "the goal was sent, not: {last}");
    let paused = crate::run_status::store::load(home, "goal-run-0").unwrap();
    assert_eq!(paused.unwrap().state, crate::run_status::State::Stopped);
}

/// Nothing is left to do, so the run is done, however little time it has left.
#[tokio::test]
async fn a_resume_with_no_work_left_is_done_not_late() {
    if !sockets_enabled("a_resume_with_no_work_left") {
        return;
    }
    let _env = quiet_env();
    let dir = queue_fed_home("sub");
    let home = dir.path();
    let (member, mut cp) = paused_then_settled(home, None).await;
    cp.active_elapsed_ms = cp.deadline_ms;

    assert_eq!(resume_run(home, &cp).await, (LoopStop::QueueDrained, 1));
    assert_eq!(member.load(Ordering::SeqCst), 1);
}

/// A pause between iterations holds no work to go back to, which is not the
/// same as an empty queue: a job may have been queued since.
#[tokio::test]
async fn a_job_queued_during_a_pause_between_iterations_is_done() {
    if !sockets_enabled("a_job_queued_during_a_pause") {
        return;
    }
    let _env = quiet_env();
    let dir = queue_fed_home("sub");
    let home = dir.path();
    let (member, mut cp) = paused_then_settled(home, None).await;
    // What such a pause writes, once iteration 1 is complete.
    (cp.iteration, cp.job_id, cp.procedure) = (1, None, vec![]);
    let queued = jobs::enqueue_job(home, "dev", "a later job", "cli").unwrap();

    assert_eq!(resume_run(home, &cp).await, (LoopStop::QueueDrained, 2));
    assert_eq!(member.load(Ordering::SeqCst), 2);
    let all = jobs::list_jobs_raw(home, "dev").unwrap();
    let job = all.iter().find(|j| j.id == queued.id).unwrap();
    assert_eq!(job.status, JobStatus::Done);
}

/// The finish rule can change during a pause too. What the run was in the
/// middle of is still finished before an empty queue ends it.
#[tokio::test]
async fn work_under_way_is_finished_when_the_rule_became_queue_empty() {
    if !sockets_enabled("work_under_way_is_finished") {
        return;
    }
    let _env = quiet_env();
    for later_jobs in [0, 1] {
        let dir = queue_fed_home("sub");
        let home = dir.path();
        let (member, mut cp) = paused_then_settled(home, None).await;
        // What a pause in iteration 2, on the standing goal, writes.
        (cp.iteration, cp.job_id) = (1, None);
        for _ in 0..later_jobs {
            jobs::enqueue_job(home, "dev", "a later job", "cli").unwrap();
        }

        let done = 2 + later_jobs;
        let end = resume_run(home, &cp).await;
        assert_eq!(end, (LoopStop::QueueDrained, done));
        assert_eq!(member.load(Ordering::SeqCst), done as usize);
    }
}
