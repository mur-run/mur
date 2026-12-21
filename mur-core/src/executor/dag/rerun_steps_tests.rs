//! #2954: a delegation that succeeded records its `ToolResult`, so a resumed
//! run skips it instead of dispatching (and billing) it again; and `rerun`
//! dispatches exactly the named steps, each fed its dependencies' recorded
//! outputs, without rewriting a single earlier event.
//!
//! The fake member listens on a unix socket, so these are gated behind
//! `MUR_TEST_SOCKETS=1` like the other socket tests of this module.

use super::*;
use mur_common::channel::EventKind;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::sync::Mutex;

fn sockets_enabled(test: &str) -> bool {
    let on = std::env::var("MUR_TEST_SOCKETS").as_deref() == Ok("1");
    if !on {
        eprintln!("skipping {test}: set MUR_TEST_SOCKETS=1");
    }
    on
}

/// A running member `name` that completes every `channel/delegate` turn with
/// the reply `"<name> did: <first line of the goal>"`, recording each goal it
/// was sent.
fn completing_member(home: &Path, name: &str) -> Arc<Mutex<Vec<String>>> {
    let sock = home.join(format!("{name}.sock"));
    let listener = UnixListener::bind(&sock).unwrap();
    let agent_dir = home.join("agents").join(name);
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("running.lock"),
        serde_json::json!({
            "schema": 1, "uuid": format!("u-{name}"), "name": name, "pid": 1, "ppid": 1,
            "started_at": "t", "binary_version": "test", "proto_version": mur_common::build::A2A_PROTO_VERSION,
            "transports": { "stdio": true, "unix_socket": sock.to_str().unwrap() },
            "card_digest": "d", "capabilities": [],
        })
        .to_string(),
    )
    .unwrap();
    let goals = Arc::new(Mutex::new(Vec::new()));
    let (seen, member) = (goals.clone(), name.to_string());
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { break };
            let (seen, member) = (seen.clone(), member.clone());
            std::thread::spawn(move || {
                let mut w = conn.try_clone().unwrap();
                let mut line = String::new();
                if BufReader::new(conn).read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                let result = if req["method"] == "channel/delegate" {
                    let goal = req["params"]["message"]["parts"][0]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    let first = goal.lines().next().unwrap_or_default().to_string();
                    seen.lock().unwrap().push(goal);
                    serde_json::json!({
                        "id": req["params"]["task_id"],
                        "status": { "state": "completed" },
                        "messages": [{ "role": "agent",
                            "parts": [{ "kind": "text", "text": format!("{member} did: {first}") }] }],
                    })
                } else {
                    serde_json::json!({})
                };
                let reply = serde_json::json!({"jsonrpc":"2.0","id":req["id"],"result":result});
                let _ = writeln!(w, "{reply}");
            });
        }
    });
    goals
}

fn delegate(id: &str, member: &str, deps: &[&str]) -> ProcedureStep {
    ProcedureStep {
        id: Some(id.to_string()),
        description: format!("{id} step"),
        intent: Some(format!("do {id}")),
        delegate_to: Some(member.to_string()),
        depends_on: deps.iter().map(|d| d.to_string()).collect(),
        ..Default::default()
    }
}

fn setup(home: &Path) -> String {
    crate::channel_writer::plant_writer_identity(home);
    let svc = ChannelService::open(home).unwrap();
    svc.create_for_workflow("rerun-steps", mur_channel::service::ChannelOwner::Legacy)
        .unwrap()
        .id
}

fn opts(cid: &str, rerun: &[&str]) -> DagExecOptions<'static> {
    DagExecOptions {
        channel_id: Some(cid.to_string()),
        run_id: "run-rerun-steps".into(),
        yes: true,
        rerun: rerun.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

fn procedure() -> Procedure {
    Procedure {
        variables: vec![],
        steps: vec![
            delegate("a", "member", &[]),
            delegate("b", "member", &[]),
            delegate("deliver", "member", &["a", "b"]),
        ],
    }
}

#[tokio::test]
async fn a_completed_delegation_is_skipped_on_resume() {
    if !sockets_enabled("a_completed_delegation_is_skipped_on_resume") {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let cid = setup(tmp.path());
    let goals = completing_member(tmp.path(), "member");

    for _ in 0..2 {
        let out = execute_dag(tmp.path(), "rerun-steps", &procedure(), &opts(&cid, &[]))
            .await
            .unwrap();
        assert_eq!(out.status, PipelineStatus::Success);
    }

    assert_eq!(
        goals.lock().unwrap().len(),
        3,
        "the resumed run must not dispatch completed delegations again"
    );
    let results = ChannelService::open(tmp.path())
        .unwrap()
        .load_events(&cid)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == EventKind::ToolResult)
        .count();
    assert_eq!(results, 3, "one ToolResult per delegation");
}

#[tokio::test]
async fn rerun_dispatches_only_the_named_step_with_its_dependencies_outputs() {
    if !sockets_enabled("rerun_dispatches_only_the_named_step") {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let cid = setup(tmp.path());
    let goals = completing_member(tmp.path(), "member");
    let svc = ChannelService::open(tmp.path()).unwrap();

    execute_dag(tmp.path(), "rerun-steps", &procedure(), &opts(&cid, &[]))
        .await
        .unwrap();
    let before = svc.load_events(&cid).unwrap();
    for _ in 0..2 {
        let out = execute_dag(
            tmp.path(),
            "rerun-steps",
            &procedure(),
            &opts(&cid, &["deliver"]),
        )
        .await
        .unwrap();
        assert_eq!(out.status, PipelineStatus::Success);
    }

    let goals = goals.lock().unwrap().clone();
    assert_eq!(
        goals.len(),
        5,
        "3 first, then `deliver` alone twice: {goals:?}"
    );
    for g in &goals[3..] {
        assert!(g.starts_with("do deliver"), "only deliver re-runs: {g:?}");
        assert!(g.contains("member did: do a"), "a's output threaded: {g:?}");
        assert!(g.contains("member did: do b"), "b's output threaded: {g:?}");
    }

    let after = svc.load_events(&cid).unwrap();
    for (old, new) in before.iter().zip(&after) {
        assert_eq!(
            (old.seq, &old.payload, &old.idempotency_key),
            (new.seq, &new.payload, &new.idempotency_key),
            "earlier events are never rewritten"
        );
    }
    let generations: Vec<u64> = after
        .iter()
        .filter(|e| e.kind == EventKind::ToolResult && e.payload["step_id"] == "deliver")
        .map(|e| e.payload["rerun"].as_u64().unwrap_or(0))
        .collect();
    assert_eq!(generations, vec![0, 1, 2], "each rerun is a new generation");
}

#[test]
fn next_rerun_counts_past_every_recorded_generation() {
    let ev = |payload: serde_json::Value| mur_common::channel::ChannelEvent {
        seq: 0,
        ts: chrono::Utc::now(),
        actor: mur_common::channel::ChannelActor::System,
        kind: EventKind::ToolResult,
        payload,
        idempotency_key: None,
        sig: None,
        key_version: None,
        prev_hash: None,
    };
    let events = vec![
        ev(serde_json::json!({"run_id": "r", "step_id": "s"})),
        ev(serde_json::json!({"run_id": "r", "step_id": "s", "rerun": 2})),
        ev(serde_json::json!({"run_id": "other", "step_id": "s", "rerun": 7})),
    ];
    assert_eq!(super::recorded::next_rerun(&events, "r", "s"), 3);
    assert_eq!(super::recorded::next_rerun(&events, "r", "t"), 1);
}

/// A hand-built channel event, for driving `recorded::` directly.
fn event(
    seq: u64,
    actor: mur_common::channel::ChannelActor,
    kind: EventKind,
    payload: serde_json::Value,
) -> mur_common::channel::ChannelEvent {
    mur_common::channel::ChannelEvent {
        seq,
        ts: chrono::Utc::now(),
        actor,
        kind,
        payload,
        idempotency_key: None,
        sig: None,
        key_version: None,
        prev_hash: None,
    }
}

/// I2: a delegation's full reply reaches dependents even past the excerpt
/// cap, and with it in hand there is nothing to warn about.
#[test]
fn a_delegations_full_reply_outranks_its_excerpt_without_a_warning() {
    use mur_common::channel::ChannelActor;
    let long = "r".repeat(CHANNEL_EXCERPT_MAX_CHARS + 500);
    let (excerpt, truncated) = super::recorded::output_excerpt(&long);
    let done = event(
        2,
        ChannelActor::System,
        EventKind::ToolResult,
        serde_json::json!({"run_id": "r", "step_id": "d", "success": true,
            "member": "member", "child_task_id": "ct-1",
            "output": excerpt, "truncated": truncated}),
    );
    let events = vec![
        event(
            1,
            ChannelActor::Agent {
                id: "member".into(),
            },
            EventKind::Message,
            serde_json::json!({"task_id": "ct-1", "text": long}),
        ),
        done.clone(),
    ];
    let (text, warning) = super::recorded::completed_output(&events, &done, "d");
    assert_eq!(
        text.chars().count(),
        long.chars().count(),
        "the full reply, not the excerpt"
    );
    assert_eq!(warning, None);
}

/// I2: a delegation with no reply on the channel falls back to its
/// `ToolResult` — and says so when that excerpt is cut short or empty.
#[test]
fn a_delegation_falling_back_to_its_excerpt_is_warned_about() {
    use mur_common::channel::ChannelActor;
    let long = "r".repeat(CHANNEL_EXCERPT_MAX_CHARS + 500);
    let (excerpt, truncated) = super::recorded::output_excerpt(&long);
    // A reply to some OTHER task must not stand in for this one, nor one
    // under this task id from an agent the step was not delegated to.
    let stray = event(
        1,
        ChannelActor::Agent {
            id: "member".into(),
        },
        EventKind::Message,
        serde_json::json!({"task_id": "ct-other", "text": long}),
    );
    let impostor = event(
        2,
        ChannelActor::Agent {
            id: "someone-else".into(),
        },
        EventKind::Message,
        serde_json::json!({"task_id": "ct-1", "text": long}),
    );
    for (payload, expect) in [
        (
            serde_json::json!({"output": excerpt, "truncated": truncated}),
            "excerpt",
        ),
        (serde_json::json!({}), "no output text"),
    ] {
        let mut payload = payload;
        payload["member"] = "member".into();
        payload["child_task_id"] = "ct-1".into();
        payload["success"] = true.into();
        let done = event(3, ChannelActor::System, EventKind::ToolResult, payload);
        let events = vec![stray.clone(), impostor.clone(), done.clone()];
        let (_, warning) = super::recorded::completed_output(&events, &done, "d");
        let warning = warning.expect("the fallback is warned about");
        assert!(warning.contains(expect), "{warning:?}");
    }
}

/// I1: a step counts as done only if its LATEST recorded row succeeded. A
/// rerun that failed must not leave the older success standing in for it —
/// and once the step does succeed again, that success is what later
/// resumes see (it must not be swallowed by the original row's key).
#[tokio::test]
async fn a_failed_rerun_is_not_covered_by_an_older_success() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cid = setup(tmp.path());
    let (a_runs, b_runs, b_fail) = (
        tmp.path().join("a-runs"),
        tmp.path().join("b-runs"),
        tmp.path().join("b-fail"),
    );
    let cmd = |id: &str, deps: &[&str], body: String| ProcedureStep {
        id: Some(id.to_string()),
        description: format!("{id} step"),
        depends_on: deps.iter().map(|d| d.to_string()).collect(),
        command: Some(body),
        ..Default::default()
    };
    let procedure = Procedure {
        variables: vec![],
        steps: vec![
            cmd(
                "a",
                &[],
                format!("echo x >> '{}'; echo a-out", a_runs.display()),
            ),
            cmd(
                "b",
                &["a"],
                format!(
                    "echo x >> '{}'; test ! -e '{}'",
                    b_runs.display(),
                    b_fail.display()
                ),
            ),
        ],
    };
    let count = |p: &Path| std::fs::read_to_string(p).map_or(0, |s| s.lines().count());
    let run = |rerun: &'static [&'static str]| {
        let (home, cid, procedure) = (tmp.path(), cid.clone(), procedure.clone());
        async move { execute_dag(home, "rerun-steps", &procedure, &opts(&cid, rerun)).await }
    };

    assert_eq!(run(&[]).await.unwrap().status, PipelineStatus::Success);
    std::fs::write(&b_fail, "").unwrap();
    // `--rerun a --downstream`: a succeeds again, b fails.
    let _ = run(&["a", "b"]).await;
    assert_eq!((count(&a_runs), count(&b_runs)), (2, 2));
    std::fs::remove_file(&b_fail).unwrap();

    let resumed = run(&[]).await.unwrap();
    assert_eq!(resumed.status, PipelineStatus::Success);
    assert_eq!(count(&b_runs), 3, "b's latest row failed: it runs again");
    assert_eq!(count(&a_runs), 2, "a's latest row succeeded: skipped");

    assert_eq!(run(&[]).await.unwrap().status, PipelineStatus::Success);
    assert_eq!(
        count(&b_runs),
        3,
        "b's new success was recorded and is now latest"
    );
}
