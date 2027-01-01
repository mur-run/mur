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
                sccache: None,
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

fn spec() -> TaskSpec {
    TaskSpec {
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
    }
}

async fn late_job_is_stopped(v1: bool) {
    let dir = tempfile::tempdir().unwrap();
    let jobs = JobTable::new();
    let runner = Arc::new(TaskRunner::new_stub_slow().with_bash_jobs(jobs.clone()));
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let turn = tokio::spawn({
        let runner = runner.clone();
        async move { runner.run_sync_streaming(spec(), tx, None).await }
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

/// Slow to let go: dropping its call takes `LET_GO`, then sets `stopped`.
struct SlowToStop {
    started: Arc<tokio::sync::Notify>,
    stopped: Arc<std::sync::atomic::AtomicBool>,
}

/// Far above what the rest of a cancel takes, so a turn that does not wait for
/// the call is seen ending first.
const LET_GO: Duration = Duration::from_millis(500);

struct LetGo(Arc<std::sync::atomic::AtomicBool>);

impl Drop for LetGo {
    fn drop(&mut self) {
        std::thread::sleep(LET_GO);
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl crate::tools::ToolExecutor for SlowToStop {
    fn name(&self) -> &str {
        "slow_to_stop"
    }
    fn def(&self) -> crate::llm::ToolDef {
        crate::llm::ToolDef {
            name: "slow_to_stop".into(),
            description: "a tool for tests".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(
        &self,
        _input: serde_json::Value,
    ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        let _let_go = LetGo(self.stopped.clone());
        self.started.notify_one();
        std::future::pending().await
    }
}

/// A CLI's tool calls run outside the turn's future. The turn must wait for
/// them before it stops its jobs and sweeps its track. Two workers: the call
/// has to be able to outlast the turn for the wait to matter.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_cli_turn_waits_for_its_tool_calls() {
    use crate::protocol::a2a_server::{MethodHandler, RequestContext};
    let dir = tempfile::tempdir().unwrap();
    let _env = mur_common::test_env::EnvGuard::set([("MUR_HOME", dir.path())]);
    let backend: &'static _ = Box::leak(Box::new(mur_common::cli_backend::CliBackend {
        binary: "bash",
        headless_invocation: &["-c", "exec sleep 60"],
        ..mur_common::cli_backend::CLAUDE
    }));
    let started = Arc::new(tokio::sync::Notify::new());
    let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let runner = Arc::new(
        TaskRunner::with_cli_spawn(backend)
            .with_socket_path(dir.path().join("unused.sock"))
            .with_tools(vec![Arc::new(SlowToStop {
                started: started.clone(),
                stopped: stopped.clone(),
            })])
            .with_tools_policy(vec![mur_common::agent::ToolRule {
                pattern: "*".into(),
                policy: mur_common::agent::ToolPolicy::Allow,
                risk: None,
                bypass_builtin_tier_floor: Default::default(),
            }]),
    );
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let turn = tokio::spawn({
        let runner = runner.clone();
        async move { runner.run_sync_streaming(spec(), tx, None).await }
    });
    let trust = runner.shim_trust();
    until("the CLI turn is live", || {
        trust.calls_of(None, ID).is_some()
    })
    .await;
    let call = tokio::spawn({
        let handler = crate::protocol::methods::tools::ToolsCallHandler::new(runner.clone());
        async move {
            let params = serde_json::json!({ "task_id": ID, "name": "slow_to_stop" });
            handler.handle(Some(params), &RequestContext::owner()).await
        }
    });
    tokio::time::timeout(HANG, started.notified())
        .await
        .expect("the tool never started");

    runner.cancel(ID).await.unwrap();
    let done = tokio::time::timeout(HANG, turn).await.unwrap().unwrap();
    let stopped_first = stopped.load(std::sync::atomic::Ordering::SeqCst);

    assert!(matches!(done, TaskOutcome::Cancelled(_)), "got {done:?}");
    assert!(stopped_first, "the turn ended before its tool call stopped");
    let out = call.await.unwrap().expect("handler");
    assert_eq!(out["error_code"], "turn_ended", "{out}");
}
