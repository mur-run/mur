//! `done_when: queue-empty` and a run given its own goal: the queue does not
//! hold that goal, so an empty queue must not end the run before it is done.
//! Fake member on a unix socket, so gated behind `MUR_TEST_SOCKETS=1` like the
//! other socket tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::budget_stop_tests::{CHANNEL, MEMBER, home, serve, sockets_enabled};
use super::*;
use crate::cmd::fleet::{control, jobs};

const RUN: &str = "goal-run";
const GOAL: &str = "this run's own goal";

fn queue_fed_home() -> tempfile::TempDir {
    let dir = home("sub", "sub");
    let fleet: Fleet = serde_yaml::from_str(&format!(
        "name: dev\nchannel_id: {CHANNEL}\nmembers: [{MEMBER}]\ngoal: standing goal\n\
         loop:\n  done_when: queue-empty\n"
    ))
    .unwrap();
    store::save_fleet(dir.path(), &fleet).unwrap();
    dir
}

async fn run_with_goal(home: &Path) -> (LoopStop, u32) {
    let (stop, iterations, _) = run_guarded(
        home,
        "dev",
        None,
        None,
        None,
        Some(RUN.into()),
        Some(GOAL.into()),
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
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_FLEET_COST_PER_1K");
    let dir = queue_fed_home();
    let home = dir.path();
    jobs::enqueue_job(home, "dev", "the job", "cli").unwrap();
    let member = serve(home, MEMBER, "done", None, || {});

    assert_eq!(run_with_goal(home).await, (LoopStop::QueueDrained, 2));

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

/// The goal's turn queues a job, so the run is two turns: the goal, then that
/// job. Wherever the pause lands, the resumed run does each of them once.
#[tokio::test]
async fn a_resume_neither_drops_nor_repeats_the_goal() {
    if !sockets_enabled("a_resume_neither_drops_nor_repeats_the_goal") {
        return;
    }
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_FLEET_COST_PER_1K");
    envg.unset_var("MUR_CHANNEL_REQUIRE_SIG");
    for paused_turn in [0, 1] {
        let dir = queue_fed_home();
        let home = dir.path().to_path_buf();
        let (at, turn) = (home.clone(), Arc::new(AtomicUsize::new(0)));
        let member = serve(&home, MEMBER, "done", None, move || {
            let n = turn.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                jobs::enqueue_job(&at, "dev", "a later job", "cli").unwrap();
            }
            if n == paused_turn {
                let request = format!("run_id: {RUN}\nrequested_at: t\n");
                std::fs::write(control::paused_path(&at, "dev"), request).unwrap();
            }
        });

        let (stop, _) = run_with_goal(&home).await;
        assert_eq!(stop, LoopStop::Paused);

        let cp = resume::admit(&home, "dev").expect("resumable");
        let from = resume::resume_from(&cp, None, true).unwrap();
        let (stop, iterations, _) =
            run_guarded_from(&home, "dev", cp.goal_override.clone(), None, Some(from))
                .await
                .unwrap();
        assert_eq!((stop, iterations), (LoopStop::QueueDrained, 2));
        assert_eq!(member.load(Ordering::SeqCst), 2, "one turn each");
    }
}
