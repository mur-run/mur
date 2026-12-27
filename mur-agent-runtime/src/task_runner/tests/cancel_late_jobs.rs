//! A cancel waits for the turn's jobs before it signals the turn, so the turn
//! can start another job meanwhile. That one must not outlive the turn.

use super::*;
use crate::tools::bash_jobs::{CURRENT_TASK_ID, JobTable, SpawnSpec, pid_alive};
use std::time::Duration;

const ID: &str = "late-jobs";
/// Far above what any step here takes; only a hang reaches it.
const HANG: Duration = Duration::from_secs(20);

async fn spawn_job(jobs: &JobTable, dir: &std::path::Path, command: &str) -> u32 {
    let id = CURRENT_TASK_ID
        .scope(ID.to_string(), async {
            jobs.spawn(SpawnSpec {
                command,
                cwd: dir,
                env: vec![("PATH".into(), std::env::var("PATH").unwrap_or_default())],
                spool_dir: dir,
                vault: None,
                slot: None,
            })
        })
        .await
        .unwrap();
    jobs.pid(&id).unwrap()
}

async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(HANG, async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

async fn late_job_is_stopped(v1: bool) {
    let dir = tempfile::tempdir().unwrap();
    let jobs = JobTable::new();
    let runner = Arc::new(TaskRunner::new_stub_slow().with_bash_jobs(jobs.clone()));
    let spec = TaskSpec {
        cwd: None,
        input: mur_common::a2a::Message {
            role: "user".into(),
            parts: vec![mur_common::a2a::MessagePart::Text {
                text: "slow".into(),
            }],
        },
        context_task_id: None,
        task_id: Some(ID.to_string()),
        intent: RequestIntent::Interactive,
        output_artifact_path: None,
        active_fleet: None,
        active_team: None,
        attended: true,
        deadline_secs: None,
        tool_allowlist: None,
        consult_scope: None,
        channel: None,
        session_override: None,
    };
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let turn = tokio::spawn({
        let runner = runner.clone();
        async move { runner.run_sync_streaming(spec, tx, None).await }
    });
    let signalled = || !runner.cancel_signals.lock().unwrap().contains_key(ID);
    until("the turn is cancellable", || !signalled()).await;

    // Ignores SIGTERM, so the cancel sits out the kill grace on it.
    let stubborn = spawn_job(
        &jobs,
        dir.path(),
        "trap '' TERM; touch ready; while :; do sleep 1; done",
    )
    .await;
    until("the trap is set", || dir.path().join("ready").exists()).await;

    let cancel = tokio::spawn({
        let runner = runner.clone();
        async move {
            if v1 {
                runner.cancel_turn(ID).await.map(|_| ()).unwrap();
            } else {
                runner.cancel(ID).await.unwrap();
            }
        }
    });
    until("the cancel has listed the jobs", signalled).await;
    let late = spawn_job(&jobs, dir.path(), "sleep 30").await;
    assert!(
        !cancel.is_finished(),
        "the late job was not started in time"
    );

    cancel.await.unwrap();
    let done = tokio::time::timeout(HANG, turn).await.unwrap().unwrap();
    let late_alive = pid_alive(late);
    jobs.kill_all().await;

    assert!(matches!(done, TaskOutcome::Cancelled(_)), "got {done:?}");
    assert!(!pid_alive(stubborn), "the listed job still runs");
    assert!(!late_alive, "the late job outlived the cancelled turn");
}

#[tokio::test]
async fn cancel_stops_a_job_started_while_it_waits() {
    late_job_is_stopped(false).await;
}

#[tokio::test]
async fn cancel_turn_stops_a_job_started_while_it_waits() {
    late_job_is_stopped(true).await;
}
