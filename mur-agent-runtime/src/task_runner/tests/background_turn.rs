//! #2712: an attended turn the user moved to the background parks its
//! undecided approvals for a human instead of denying them on the ordinary
//! `hitl.timeout_secs`.

use super::*;
use crate::hitl::store::{DecisionStore, Settled};

struct Undecided;

#[async_trait::async_trait]
impl DecisionStore for Undecided {
    async fn lookup(&self, _h: &str) -> Option<Settled> {
        None
    }
    async fn record(&self, _r: mur_common::hitl::HitlResponse) {}
}

struct Run {
    outcome: TaskOutcome,
    executed: u64,
    listed: bool,
}

/// An ATTENDED turn (`can_approve: true`) whose first tool call needs a
/// human. `background` = moved to the background before the call is asked.
/// `answer` = what a human sends once the call is waiting (`None` = nobody).
async fn run_turn(background: bool, answer: Option<bool>, hitl_timeout_secs: u32) -> Run {
    use crate::llm::stub::SequenceLlm;
    let responses = vec![
        tool_call_response("c-1", "echo hi"),
        end_turn_response("OK"),
    ];
    let calls = Arc::new(AtomicU64::new(0));
    let pa = empty_pending_approvals();
    let (ntx, mut nrx) = tokio::sync::mpsc::channel(16);
    let runner = TaskRunner::with_llm(Arc::new(SequenceLlm::new(responses)))
        .with_tools(vec![Arc::new(CountingBashTool {
            calls: calls.clone(),
            seen_task: Default::default(),
        })])
        .with_tools_policy(vec![])
        .with_pending_approvals(pa.clone())
        .with_sandbox_enforcing(true)
        .with_notifier(ntx.clone())
        .with_decision_store(Arc::new(Undecided))
        .with_hitl_timeout_secs(hitl_timeout_secs)
        .with_iteration_ceiling(3);
    runner.register_client_notifier("t-bg", ntx, true).await;
    if background {
        runner
            .set_turn_background("t-bg", true)
            .await
            .expect("a registered turn can be backgrounded");
    }
    let parking = runner.parking();
    let runner = Arc::new(runner);
    let run = tokio::spawn({
        let runner = runner.clone();
        async move {
            let mut spec = loop_spec("background");
            spec.task_id = Some("t-bg".into());
            runner.run_sync(spec).await
        }
    });
    // Wait for the prompt the attached client would see; a human answers it
    // by `hitl_id`, exactly as `tool/hitl_respond` does.
    let mut listed = false;
    'wait: for _ in 0..300 {
        while let Ok(n) = nrx.try_recv() {
            if n["method"] != "tool/approval_needed" {
                continue;
            }
            listed = !parking.list().is_empty();
            if let Some(allow) = answer {
                let id = n["params"]["hitl_id"].as_str().unwrap().to_string();
                if let Some(tx) = pa.lock().await.remove(&id) {
                    let _ = tx.send(crate::hitl::HitlDecision {
                        release: None,
                        allow,
                        reason: None,
                        surface: Some("cli".into()),
                        awaiting_human: false,
                        refusal_code: None,
                    });
                }
            }
            break 'wait;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), run)
        .await
        .expect("the turn must end once answered or out of time")
        .unwrap();
    assert!(parking.list().is_empty(), "nothing stays listed afterwards");
    Run {
        outcome,
        executed: calls.load(Ordering::Relaxed),
        listed,
    }
}

/// The point of the issue: past `hitl.timeout_secs` a backgrounded call is
/// still waiting, so a human answering later still gets it to run. The
/// timeout is 1 s here; the answer lands well after it.
#[tokio::test]
async fn a_backgrounded_call_outlives_the_ordinary_timeout() {
    use crate::llm::stub::SequenceLlm;
    let calls = Arc::new(AtomicU64::new(0));
    let pa = empty_pending_approvals();
    let (ntx, mut nrx) = tokio::sync::mpsc::channel(16);
    let runner = TaskRunner::with_llm(Arc::new(SequenceLlm::new(vec![
        tool_call_response("c-1", "echo hi"),
        end_turn_response("OK"),
    ])))
    .with_tools(vec![Arc::new(CountingBashTool {
        calls: calls.clone(),
        seen_task: Default::default(),
    })])
    .with_tools_policy(vec![])
    .with_pending_approvals(pa.clone())
    .with_sandbox_enforcing(true)
    .with_notifier(ntx.clone())
    .with_decision_store(Arc::new(Undecided))
    .with_hitl_timeout_secs(1)
    .with_iteration_ceiling(3);
    runner.register_client_notifier("t-bg", ntx, true).await;
    runner.set_turn_background("t-bg", true).await.unwrap();
    let runner = Arc::new(runner);
    let run = tokio::spawn({
        let runner = runner.clone();
        async move {
            let mut spec = loop_spec("background");
            spec.task_id = Some("t-bg".into());
            runner.run_sync(spec).await
        }
    });
    let prompt = loop {
        if let Some(n) = nrx.recv().await
            && n["method"] == "tool/approval_needed"
        {
            break n;
        }
    };
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    assert!(!run.is_finished(), "the call must still be waiting");
    let id = prompt["params"]["hitl_id"].as_str().unwrap();
    let tx = pa
        .lock()
        .await
        .remove(id)
        .expect("still awaiting an answer");
    let _ = tx.send(crate::hitl::HitlDecision {
        release: None,
        allow: true,
        reason: None,
        surface: Some("cli".into()),
        awaiting_human: false,
        refusal_code: None,
    });
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), run)
        .await
        .expect("answered, so the turn ends")
        .unwrap();
    assert!(matches!(outcome, TaskOutcome::Completed(_)), "{outcome:?}");
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

/// A backgrounded call is listed where `hitl/pending` looks.
#[tokio::test]
async fn a_backgrounded_call_is_listed_as_parked_and_runs_when_approved() {
    let r = run_turn(true, Some(true), 30).await;
    assert!(r.listed, "must be visible to `hitl pending`");
    assert!(
        matches!(r.outcome, TaskOutcome::Completed(_)),
        "{:?}",
        r.outcome
    );
    assert_eq!(r.executed, 1);
}

/// A denial from the human is still a denial.
#[tokio::test]
async fn a_backgrounded_call_a_human_denies_does_not_run() {
    let r = run_turn(true, Some(false), 30).await;
    assert_eq!(r.executed, 0);
    match r.outcome {
        TaskOutcome::Failed(t) => assert_eq!(t.error.unwrap().code, "hitl_denied"),
        other => panic!("expected Failed, got {other:?}"),
    }
}

/// #2770: a foreground (watched) call nobody answers in time is no longer
/// denied: once the ordinary timeout runs out it parks — listed, announced by
/// `tool/approval_extended` — and a human answering later still runs it.
#[tokio::test]
async fn a_foreground_call_parks_when_the_ordinary_timeout_runs_out() {
    use crate::llm::stub::SequenceLlm;
    let calls = Arc::new(AtomicU64::new(0));
    let pa = empty_pending_approvals();
    let (ntx, mut nrx) = tokio::sync::mpsc::channel(16);
    let runner = TaskRunner::with_llm(Arc::new(SequenceLlm::new(vec![
        tool_call_response("c-1", "echo hi"),
        end_turn_response("OK"),
    ])))
    .with_tools(vec![Arc::new(CountingBashTool {
        calls: calls.clone(),
        seen_task: Default::default(),
    })])
    .with_tools_policy(vec![])
    .with_pending_approvals(pa.clone())
    .with_sandbox_enforcing(true)
    .with_notifier(ntx.clone())
    .with_decision_store(Arc::new(Undecided))
    .with_hitl_timeout_secs(1)
    .with_iteration_ceiling(3);
    runner.register_client_notifier("t-fg", ntx, true).await;
    let parking = runner.parking();
    let runner = Arc::new(runner);
    let run = tokio::spawn({
        let runner = runner.clone();
        async move {
            let mut spec = loop_spec("foreground");
            spec.task_id = Some("t-fg".into());
            runner.run_sync(spec).await
        }
    });
    let prompt = loop {
        if let Some(n) = nrx.recv().await
            && n["method"] == "tool/approval_needed"
        {
            break n;
        }
    };
    assert!(parking.list().is_empty(), "not parked while still in time");
    let extended = loop {
        if let Some(n) = nrx.recv().await
            && n["method"] == "tool/approval_extended"
        {
            break n;
        }
    };
    assert_eq!(
        extended["params"]["hitl_ids"],
        serde_json::json!([prompt["params"]["hitl_id"]])
    );
    assert_eq!(parking.list().len(), 1, "listed for `hitl pending`");
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert!(!run.is_finished(), "past the timeout, still waiting");
    let id = prompt["params"]["hitl_id"].as_str().unwrap();
    let tx = pa
        .lock()
        .await
        .remove(id)
        .expect("still awaiting an answer");
    let _ = tx.send(crate::hitl::HitlDecision {
        release: None,
        allow: true,
        reason: None,
        surface: Some("cli".into()),
        awaiting_human: false,
        refusal_code: None,
    });
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), run)
        .await
        .expect("answered, so the turn ends")
        .unwrap();
    assert!(matches!(outcome, TaskOutcome::Completed(_)), "{outcome:?}");
    assert_eq!(calls.load(Ordering::Relaxed), 1, "runs once");
    assert!(parking.list().is_empty(), "unlisted once settled");
}

/// Bringing the turn back stops the parking for calls asked afterwards.
#[tokio::test]
async fn foregrounding_again_restores_the_ordinary_path() {
    let r = TaskRunner::new_stub_echo();
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    r.register_client_notifier("t", tx, true).await;
    r.set_turn_background("t", true).await.unwrap();
    assert!(r.parking().is_background("t"));
    r.set_turn_background("t", false).await.unwrap();
    assert!(!r.parking().is_background("t"));
    assert!(r.set_turn_background("ghost", true).await.is_err());
}

/// The common case for `Ctrl+B`: the call is ALREADY waiting in the
/// foreground when the user backgrounds the turn. It must stop counting down
/// toward the 1 s timeout, get listed, and still run when approved later.
#[tokio::test]
async fn a_call_already_waiting_is_upgraded_when_the_turn_is_backgrounded() {
    use crate::llm::stub::SequenceLlm;
    let calls = Arc::new(AtomicU64::new(0));
    let pa = empty_pending_approvals();
    let (ntx, mut nrx) = tokio::sync::mpsc::channel(16);
    let runner = TaskRunner::with_llm(Arc::new(SequenceLlm::new(vec![
        tool_call_response("c-1", "echo hi"),
        end_turn_response("OK"),
    ])))
    .with_tools(vec![Arc::new(CountingBashTool {
        calls: calls.clone(),
        seen_task: Default::default(),
    })])
    .with_tools_policy(vec![])
    .with_pending_approvals(pa.clone())
    .with_sandbox_enforcing(true)
    .with_notifier(ntx.clone())
    .with_decision_store(Arc::new(Undecided))
    .with_hitl_timeout_secs(2)
    .with_iteration_ceiling(3);
    runner.register_client_notifier("t-bg", ntx, true).await;
    let parking = runner.parking();
    let runner = Arc::new(runner);
    let run = tokio::spawn({
        let runner = runner.clone();
        async move {
            let mut spec = loop_spec("background");
            spec.task_id = Some("t-bg".into());
            runner.run_sync(spec).await
        }
    });
    let prompt = loop {
        if let Some(n) = nrx.recv().await
            && n["method"] == "tool/approval_needed"
        {
            break n;
        }
    };
    assert!(parking.list().is_empty(), "foreground ask is not parked");
    let mut extended = None;
    // Background it while the call waits, well inside the 2 s timeout.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    runner.set_turn_background("t-bg", true).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(parking.list().len(), 1, "now listed as parked");
    // Clients that counted down to the original `timeout_ms` are told.
    while let Ok(n) = nrx.try_recv() {
        if n["method"] == "tool/approval_extended" {
            extended = Some(n);
        }
    }
    let extended = extended.expect("an upgrade announces the new wait");
    assert_eq!(
        extended["params"]["hitl_ids"],
        serde_json::json!([prompt["params"]["hitl_id"]])
    );
    assert!(extended["params"]["timeout_ms"].as_u64().unwrap() > 60 * 60 * 1000);
    // Past the original timeout the call must still be waiting.
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    assert!(!run.is_finished(), "the upgraded call must not time out");
    let id = prompt["params"]["hitl_id"].as_str().unwrap();
    let tx = pa
        .lock()
        .await
        .remove(id)
        .expect("still awaiting an answer");
    let _ = tx.send(crate::hitl::HitlDecision {
        release: None,
        allow: true,
        reason: None,
        surface: Some("cli".into()),
        awaiting_human: false,
        refusal_code: None,
    });
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), run)
        .await
        .expect("answered, so the turn ends")
        .unwrap();
    assert!(matches!(outcome, TaskOutcome::Completed(_)), "{outcome:?}");
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

/// An upgraded call that gets answered must leave `hitl/pending` at once, not
/// linger until the turn ends. A second call keeps the turn open, so "the turn
/// ended" cannot explain an empty list.
#[tokio::test]
async fn an_upgraded_call_is_unlisted_as_soon_as_it_is_answered() {
    use crate::llm::stub::SequenceLlm;
    let pa = empty_pending_approvals();
    let (ntx, mut nrx) = tokio::sync::mpsc::channel(16);
    let runner = TaskRunner::with_llm(Arc::new(SequenceLlm::new(vec![
        tool_call_response("c-1", "echo hi"),
        tool_call_response("c-2", "echo again"),
        end_turn_response("OK"),
    ])))
    .with_tools(vec![Arc::new(CountingBashTool {
        calls: Arc::new(AtomicU64::new(0)),
        seen_task: Default::default(),
    })])
    .with_tools_policy(vec![])
    .with_pending_approvals(pa.clone())
    .with_sandbox_enforcing(true)
    .with_notifier(ntx.clone())
    .with_decision_store(Arc::new(Undecided))
    .with_hitl_timeout_secs(30)
    .with_iteration_ceiling(4);
    runner.register_client_notifier("t-bg", ntx, true).await;
    let parking = runner.parking();
    let runner = Arc::new(runner);
    let run = tokio::spawn({
        let runner = runner.clone();
        async move {
            let mut spec = loop_spec("background");
            spec.task_id = Some("t-bg".into());
            runner.run_sync(spec).await
        }
    });
    let first = loop {
        if let Some(n) = nrx.recv().await
            && n["method"] == "tool/approval_needed"
        {
            break n;
        }
    };
    runner.set_turn_background("t-bg", true).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(parking.list().len(), 1);
    let id = first["params"]["hitl_id"].as_str().unwrap();
    let tx = pa.lock().await.remove(id).expect("waiting");
    let _ = tx.send(crate::hitl::HitlDecision {
        release: None,
        allow: true,
        reason: None,
        surface: Some("cli".into()),
        awaiting_human: false,
        refusal_code: None,
    });
    // The second call is asked in the (now background) turn and parks.
    let second = loop {
        if let Some(n) = nrx.recv().await
            && n["method"] == "tool/approval_needed"
        {
            break n;
        }
    };
    let listed: Vec<_> = parking.list().into_iter().map(|c| c.hitl_id).collect();
    assert_eq!(
        listed,
        vec![second["params"]["hitl_id"].as_str().unwrap().to_string()],
        "only the call still waiting is listed"
    );
    run.abort();
}

/// #2748 review: `turn/background` racing the turn's end. The answer the
/// client gets must match who writes the reply. The turn's end is landed
/// deterministically inside the handoff, right after the flag write — the
/// window where the old re-check saw the sink gone, answered `Err` for a turn
/// whose reply the runtime had already written, and murmur wrote it again.
#[tokio::test]
async fn the_background_answer_always_matches_who_writes_the_reply() {
    use crate::task_runner::turn_background::handoff_pause;
    use std::time::Duration;
    /// Long enough for an uncontended unregister; it only has to expire
    /// when the handoff (correctly) holds the sink lock.
    const UNCONTENDED: Duration = Duration::from_millis(200);
    let task = "t-race";
    let runner = Arc::new(TaskRunner::new_stub_echo());
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    runner.register_client_notifier(task, tx, true).await;
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
    let ask = tokio::spawn({
        let runner = runner.clone();
        handoff_pause::armed((reached_tx, resume_rx), async move {
            runner.set_turn_background(task, true).await
        })
    });
    reached_rx.await.expect("handoff reached the window");
    // The turn's end, in the order `run.rs` and the caller run it.
    let owned = runner.parking().settle_reply(task);
    let removed_early = tokio::time::timeout(UNCONTENDED, runner.unregister_client_notifier(task))
        .await
        .is_ok();
    assert!(
        !removed_early,
        "the turn's end removed its sink while the handoff was still deciding"
    );
    resume_tx.send(()).unwrap();
    let answer = ask.await.unwrap();
    runner.unregister_client_notifier(task).await;
    assert!(owned, "the flag was written before the turn settled");
    assert_eq!(
        answer.is_ok(),
        owned,
        "answered {answer:?} but runtime-owned = {owned}"
    );
}
