//! A cancel stops the jobs of the turn it cancelled. The id is free again as
//! soon as that turn ends, and a job the next turn starts under it is not the
//! cancel's to stop.

use super::*;
use crate::tools::bash_jobs::{CURRENT_TASK_ID, JobTable, SpawnSpec, pid_alive};
use std::time::{Duration, Instant};

const ID: &str = "reused";
/// How long the next turn is given to get in while the cancel waits for the
/// job table. It cannot when the cancel holds the signals for that long.
const NEXT_TURN_WINDOW: Duration = Duration::from_millis(500);

fn start_turn(r: &TaskRunner) -> oneshot::Receiver<()> {
    r.registry.begin(ID, None, TaskState::Working);
    let (tx, rx) = oneshot::channel();
    r.cancel_signals.lock().unwrap().insert(ID.into(), tx);
    rx
}

async fn spawn_job(jobs: &JobTable, dir: &std::path::Path, owner: &str) -> String {
    CURRENT_TASK_ID
        .scope(owner.to_string(), async {
            jobs.spawn(SpawnSpec {
                command: "sleep 30",
                cwd: dir,
                env: vec![("PATH".into(), std::env::var("PATH").unwrap_or_default())],
                spool_dir: dir,
                vault: None,
                slot: None,
                sccache: None,
            })
        })
        .await
        .unwrap()
}

/// Cancel [`ID`] while the job table is held, so the cancel stops right where
/// it looks up the jobs. If its signal is gone and the map is free by then,
/// the turn ends, the next one starts, and the second job becomes that one's.
async fn next_turns_job_survives(v1: bool) {
    let dir = tempfile::tempdir().unwrap();
    let jobs = JobTable::new();
    let runner = Arc::new(TaskRunner::new_stub_echo().with_bash_jobs(jobs.clone()));
    let _signal = start_turn(&runner);
    let own = spawn_job(&jobs, dir.path(), ID).await;
    let next = spawn_job(&jobs, dir.path(), "not-yet").await;
    let (own_pid, next_pid) = (jobs.pid(&own).unwrap(), jobs.pid(&next).unwrap());

    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn({
        let (runner, jobs) = (runner.clone(), jobs.clone());
        move || {
            jobs.hand_over_while_held_for_tests(&next, || {
                held_tx.send(()).unwrap();
                let until = Instant::now() + NEXT_TURN_WINDOW;
                while Instant::now() < until {
                    let taken = runner
                        .cancel_signals
                        .try_lock()
                        .is_ok_and(|s| !s.contains_key(ID));
                    if taken {
                        runner.registry.transition(ID, TaskState::Cancelled);
                        drop(start_turn(&runner));
                        return Some(ID.to_string());
                    }
                    std::thread::yield_now();
                }
                None
            })
        }
    });
    held_rx.recv().unwrap();
    if v1 {
        runner.cancel_turn(ID).await.unwrap();
    } else {
        runner.cancel(ID).await.unwrap();
    }
    holder.join().unwrap();

    assert!(!pid_alive(own_pid), "the cancelled turn's job still runs");
    assert!(pid_alive(next_pid), "the next turn's job was stopped");
    jobs.kill_all().await;
}

#[tokio::test]
async fn cancel_leaves_the_next_turns_jobs_running() {
    next_turns_job_survives(false).await;
}

#[tokio::test]
async fn cancel_turn_leaves_the_next_turns_jobs_running() {
    next_turns_job_survives(true).await;
}
