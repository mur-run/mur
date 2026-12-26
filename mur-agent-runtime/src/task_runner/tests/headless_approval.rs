//! #2085: a caller that cannot approve (`mur agent send`, `can_approve:
//! false`) must still honour a decision the human already made, and must be
//! told "needs a human" apart from "denied".

use super::*;
use crate::hitl::store::{DecisionStore, Settled};

struct Fixed(Option<Settled>);

#[async_trait::async_trait]
impl DecisionStore for Fixed {
    async fn lookup(&self, _h: &str) -> Option<Settled> {
        self.0
    }
    async fn record(&self, _r: mur_common::hitl::HitlResponse) {}
}

/// Counts what the run writes to the decision log, so a test can prove a
/// wait that ran out is never recorded as a decision.
#[derive(Default)]
struct Recording(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl DecisionStore for Recording {
    async fn lookup(&self, _h: &str) -> Option<Settled> {
        None
    }
    async fn record(&self, _r: mur_common::hitl::HitlResponse) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

struct Run {
    outcome: TaskOutcome,
    executed: u64,
    asked: bool,
}

async fn run_headless(settled: Option<Settled>) -> Run {
    use crate::llm::stub::SequenceLlm;
    let responses = vec![
        tool_call_response("c-1", "echo hi"),
        end_turn_response("OK"),
    ];
    let calls = Arc::new(AtomicU64::new(0));
    let (ntx, mut nrx) = tokio::sync::mpsc::channel(16);
    let runner = TaskRunner::with_llm(Arc::new(SequenceLlm::new(responses)))
        .with_tools(vec![Arc::new(CountingBashTool {
            calls: calls.clone(),
            seen_task: Default::default(),
        })])
        .with_tools_policy(vec![]) // default Ask
        .with_pending_approvals(empty_pending_approvals())
        .with_sandbox_enforcing(true)
        .with_notifier(ntx.clone())
        .with_decision_store(Arc::new(Fixed(settled)))
        .with_hitl_timeout_secs(30)
        .with_iteration_ceiling(3);
    runner
        .register_client_notifier("t-headless", ntx, false)
        .await;
    let mut spec = loop_spec("headless");
    spec.task_id = Some("t-headless".into());
    let runner = Arc::new(runner);
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), runner.run_sync(spec))
        .await
        .expect("a headless caller must never wait on the HITL timeout");
    let mut asked = false;
    while let Ok(n) = nrx.try_recv() {
        asked |= n["method"] == "tool/approval_needed";
    }
    Run {
        outcome,
        executed: calls.load(Ordering::Relaxed),
        asked,
    }
}

fn error_of(o: &TaskOutcome) -> mur_common::a2a::TaskError {
    match o {
        TaskOutcome::Failed(t) => t.error.clone().expect("a failed task carries its error"),
        other => panic!("expected Failed, got {other:?}"),
    }
}

/// The bug: an allow the human already gave (e.g. from `mur agent cli
/// --ask`) was ignored because the headless refusal ran before the store
/// was consulted.
#[tokio::test]
async fn a_remembered_allow_runs_for_a_caller_that_cannot_approve() {
    let r = run_headless(Some(Settled::Allow)).await;
    assert!(
        matches!(r.outcome, TaskOutcome::Completed(_)),
        "{:?}",
        r.outcome
    );
    assert_eq!(r.executed, 1);
    assert!(!r.asked, "a settled call must not prompt");
}

/// Acceptance 3: an explicit denial is unchanged — same code, not recoverable.
#[tokio::test]
async fn a_remembered_deny_stays_hitl_denied() {
    let r = run_headless(Some(Settled::Deny)).await;
    let e = error_of(&r.outcome);
    assert_eq!(e.code, "hitl_denied", "{}", e.message);
    assert!(!e.recoverable);
    assert_eq!(r.executed, 0);
    assert!(!r.asked);
}

/// Acceptance 2: nobody has decided yet. Still fail-closed (nothing runs,
/// nothing is asked), but the caller can tell it needs a human, and the
/// message says how to give the approval and come back.
#[tokio::test]
async fn an_undecided_call_reports_approval_required_not_denied() {
    let r = run_headless(None).await;
    let e = error_of(&r.outcome);
    assert_eq!(e.code, "hitl_approval_required", "{}", e.message);
    assert!(e.recoverable, "needs a human, not a dead end");
    assert!(e.message.contains("--ask"), "{}", e.message);
    assert!(e.message.contains("resend"), "{}", e.message);
    assert_eq!(r.executed, 0, "fail-closed: never runs unapproved");
    assert!(!r.asked, "nobody is there to answer");
}

/// #2085 option C: a headless turn that opened an approval window.
/// `answer` = what a human sends to the parked call (`None` = nobody does).
async fn run_parked(answer: Option<bool>, wait: std::time::Duration) -> (Run, bool) {
    let (run, listed, _) = run_parked_recording(answer, wait).await;
    (run, listed)
}

/// [`run_parked`], also returning how many decisions the run recorded.
async fn run_parked_recording(
    answer: Option<bool>,
    wait: std::time::Duration,
) -> (Run, bool, usize) {
    let store = Arc::new(Recording::default());
    use crate::llm::stub::SequenceLlm;
    let responses = vec![
        tool_call_response("c-1", "echo hi"),
        end_turn_response("OK"),
    ];
    let calls = Arc::new(AtomicU64::new(0));
    let pa = empty_pending_approvals();
    let (ntx, _nrx) = tokio::sync::mpsc::channel(16);
    let runner = TaskRunner::with_llm(Arc::new(SequenceLlm::new(responses)))
        .with_tools(vec![Arc::new(CountingBashTool {
            calls: calls.clone(),
            seen_task: Default::default(),
        })])
        .with_tools_policy(vec![])
        .with_pending_approvals(pa.clone())
        .with_sandbox_enforcing(true)
        .with_notifier(ntx.clone())
        .with_decision_store(store.clone())
        .with_hitl_timeout_secs(30)
        .with_iteration_ceiling(3);
    runner.register_client_notifier("t-park", ntx, false).await;
    runner.open_approval_window("t-park", wait);
    let parking = runner.parking();
    let runner = Arc::new(runner);
    let run = tokio::spawn({
        let runner = runner.clone();
        async move {
            let mut spec = loop_spec("headless");
            spec.task_id = Some("t-park".into());
            runner.run_sync(spec).await
        }
    });
    // Wait until the call is listed, as `mur agent hitl pending` would see it.
    let mut listed = false;
    for _ in 0..200 {
        if let Some(c) = parking.list().into_iter().next() {
            listed = true;
            if let Some(allow) = answer
                && let Some(tx) = pa.lock().await.remove(&c.hitl_id)
            {
                let _ = tx.send(crate::hitl::HitlDecision {
                    release: None,
                    allow,
                    reason: None,
                    surface: Some("cli".into()),
                    awaiting_human: false,
                    refusal_code: None,
                });
            }
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), run)
        .await
        .expect("a parked turn must end once answered or out of time")
        .unwrap();
    assert!(
        parking.list().is_empty(),
        "nothing stays listed after the turn"
    );
    (
        Run {
            outcome,
            executed: calls.load(Ordering::Relaxed),
            asked: false,
        },
        listed,
        store.0.load(Ordering::Relaxed),
    )
}

#[tokio::test]
async fn a_parked_call_runs_once_a_human_approves_it() {
    let (r, listed) = run_parked(Some(true), std::time::Duration::from_secs(30)).await;
    assert!(listed, "the waiting call must be visible to `hitl pending`");
    assert!(
        matches!(r.outcome, TaskOutcome::Completed(_)),
        "{:?}",
        r.outcome
    );
    assert_eq!(r.executed, 1);
}

#[tokio::test]
async fn a_parked_call_a_human_denies_is_hitl_denied() {
    let (r, _) = run_parked(Some(false), std::time::Duration::from_secs(30)).await;
    let e = error_of(&r.outcome);
    assert_eq!(e.code, "hitl_denied", "{}", e.message);
    assert_eq!(r.executed, 0);
}

/// Nobody answers: still fail-closed, still "needs a human", and the message
/// says the wait ran out rather than pretending nobody was asked.
#[tokio::test]
async fn a_parked_call_nobody_answers_is_approval_required() {
    let (r, listed) = run_parked(None, std::time::Duration::from_millis(200)).await;
    assert!(listed);
    let e = error_of(&r.outcome);
    assert_eq!(e.code, "hitl_approval_required", "{}", e.message);
    assert!(e.recoverable);
    assert!(e.message.contains("nobody answered"), "{}", e.message);
    assert_eq!(r.executed, 0, "fail-closed: never runs unapproved");
}

/// Re-review of #2838: the headless path turns a parked wait that ran out
/// into a deferral — `hitl_approval_required`, recoverable — never a deny,
/// and writes nothing to the decision log, so the next identical call asks
/// a human again.
#[tokio::test]
async fn a_parked_wait_that_runs_out_defers_and_records_nothing() {
    let (r, listed, recorded) =
        run_parked_recording(None, std::time::Duration::from_millis(200)).await;
    assert!(listed);
    let e = error_of(&r.outcome);
    assert_eq!(e.code, "hitl_approval_required", "deferred, not denied");
    assert_ne!(e.code, "hitl_denied");
    assert!(e.recoverable);
    assert_eq!(r.executed, 0);
    assert_eq!(recorded, 0, "a timeout was recorded as a decision");
}

/// #2150: a `channel/delegate` turn is one step of a fleet run. An `Ask`
/// call nobody can approve must not end the turn — the call is refused as a
/// tool result (nothing runs, the tool is withdrawn for the rest of the turn)
/// and the model finishes its deliverable, so the step keeps its output and
/// downstream steps still run.
async fn run_delegated() -> Run {
    use crate::llm::stub::SequenceLlm;
    let responses = vec![
        tool_call_response("c-1", "echo hi"),
        end_turn_response("POSITION: NO-GO"),
    ];
    let calls = Arc::new(AtomicU64::new(0));
    let (ntx, mut nrx) = tokio::sync::mpsc::channel(16);
    let runner = TaskRunner::with_llm(Arc::new(SequenceLlm::new(responses)))
        .with_tools(vec![Arc::new(CountingBashTool {
            calls: calls.clone(),
            seen_task: Default::default(),
        })])
        .with_tools_policy(vec![]) // default Ask
        .with_pending_approvals(empty_pending_approvals())
        .with_sandbox_enforcing(true)
        .with_notifier(ntx.clone())
        .with_decision_store(Arc::new(Fixed(None)))
        .with_hitl_timeout_secs(30)
        .with_iteration_ceiling(3);
    runner.mark_unattended("t-delegated").await;
    runner.mark_delegated("t-delegated").await;
    let mut spec = loop_spec("delegated");
    spec.task_id = Some("t-delegated".into());
    spec.attended = false;
    let runner = Arc::new(runner);
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), runner.run_sync(spec))
        .await
        .expect("a delegated turn must never wait on the HITL timeout");
    let mut asked = false;
    while let Ok(n) = nrx.try_recv() {
        asked |= n["method"] == "tool/approval_needed";
    }
    Run {
        outcome,
        executed: calls.load(Ordering::Relaxed),
        asked,
    }
}

#[tokio::test]
async fn a_delegated_turn_keeps_its_reply_when_a_call_needs_approval() {
    let r = run_delegated().await;
    let TaskOutcome::Completed(task) = &r.outcome else {
        panic!(
            "a refused side effect must not fail the step: {:?}",
            r.outcome
        );
    };
    let reply = task.messages.last().map(text_of).unwrap_or_default();
    assert!(reply.contains("POSITION: NO-GO"), "{reply}");
    assert_eq!(r.executed, 0, "fail-closed: never runs unapproved");
    assert!(!r.asked, "nobody is there to answer");
}

/// The refusal the model reads: names the tool, says it did not run and is
/// withdrawn, and tells the model to finish rather than retry. It must NOT
/// carry the operator's `tool-allow` remedy — a read-only reviewer's model
/// has no business widening its own permissions (#2150).
#[test]
fn the_delegate_refusal_tells_the_model_to_finish_not_retry() {
    let entry = crate::tools::guarded::withheld_from_delegate("c-1", "write_file");
    assert!(entry.is_error);
    assert!(
        matches!(
            entry.status,
            crate::tools::ToolStatus::Denied {
                scope: crate::tools::DenialScope::Tool,
                ..
            }
        ),
        "{:?}",
        entry.status
    );
    assert!(entry.content.contains("`write_file`"), "{}", entry.content);
    assert!(entry.content.contains("did not run"), "{}", entry.content);
    assert!(
        entry.content.contains("do not call it again"),
        "{}",
        entry.content
    );
    assert!(!entry.content.contains("tool-allow"), "{}", entry.content);
    // #2581: the refusal covers the effect, not just this spelling.
    assert!(
        entry.content.contains("another tool, command or language"),
        "{}",
        entry.content
    );
}

/// #2071: a turn that ends in a denial is still remembered — the user's
/// message, what ran before the gate closed, and a marker saying why it
/// stopped — so the next turn ("continue", "pop hitl again") threads onto
/// it instead of onto the turn before.
#[tokio::test]
async fn a_denied_turn_is_remembered_with_its_ledger() {
    use crate::llm::RichMessage;
    use crate::llm::stub::SequenceLlm;
    let responses = vec![
        tool_call_response("c-1", "echo hi"),
        end_turn_response("OK"),
    ];
    let calls = Arc::new(AtomicU64::new(0));
    let (ntx, _nrx) = tokio::sync::mpsc::channel(16);
    let runner = TaskRunner::with_llm(Arc::new(SequenceLlm::new(responses)))
        .with_tools(vec![Arc::new(CountingBashTool {
            calls: calls.clone(),
            seen_task: Default::default(),
        })])
        .with_tools_policy(vec![])
        .with_pending_approvals(empty_pending_approvals())
        .with_sandbox_enforcing(true)
        .with_notifier(ntx.clone())
        .with_decision_store(Arc::new(Fixed(Some(Settled::Deny))))
        .with_hitl_timeout_secs(30)
        .with_iteration_ceiling(3);
    runner
        .register_client_notifier("t-denied", ntx, false)
        .await;
    let mut spec = loop_spec("rebase it");
    spec.task_id = Some("t-denied".into());
    let outcome = runner.run_sync(spec).await;
    let e = error_of(&outcome);
    assert_eq!(e.code, "hitl_denied", "{}", e.message);

    let store = runner.conversations.lock().unwrap();
    let h = store
        .map
        .get("t-denied")
        .expect("a failed turn is remembered");
    assert_eq!(h.len(), 3, "user, marker, ledger: {h:?}");
    assert!(
        matches!(&h[0], RichMessage::Text { role, content } if role == "user" && content == "rebase it")
    );
    match &h[1] {
        RichMessage::Text { role, content } => {
            assert_eq!(role, "agent");
            assert!(content.starts_with("turn ended: "), "{content}");
            assert!(content.contains("tool call denied"), "{content}");
        }
        other => panic!("expected the end marker, got {other:?}"),
    }
    match &h[2] {
        RichMessage::TurnLedger { memory, .. } => {
            assert!(!memory.narrative_only, "the denied call is on the record");
            assert_eq!(memory.tools[0].tool, "bash");
            assert_eq!(
                memory.tools[0].status,
                crate::turn_ledger::ToolMemoryStatus::Denied
            );
            assert_eq!(memory.tools[0].target, "echo hi");
        }
        other => panic!("expected TurnLedger, got {other:?}"),
    }
    drop(store);
    // The slot is per-turn: nothing is left behind once the turn settled.
    assert!(
        runner.partial_ledgers.lock().unwrap().is_empty(),
        "partial ledger slot must be taken when the turn ends"
    );
}

/// A `bash` that answers its first call at once and parks every later one
/// until dropped — the shape of a batch the user cancels mid-way.
struct FirstThenHang {
    calls: Arc<AtomicU64>,
}

#[async_trait::async_trait]
impl crate::tools::ToolExecutor for FirstThenHang {
    fn name(&self) -> &str {
        "bash"
    }
    fn def(&self) -> crate::llm::ToolDef {
        crate::llm::ToolDef {
            name: "bash".into(),
            description: "test bash tool".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(
        &self,
        _input: serde_json::Value,
    ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
            return Ok("ran".to_string().into());
        }
        std::future::pending().await
    }
}

/// Review P2 on #2275: one response, two calls; the first completes, the
/// user cancels while the second is running. The completed call must be in
/// the remembered ledger, not just the batches of earlier iterations.
#[tokio::test]
async fn a_cancelled_batch_remembers_the_calls_that_completed() {
    use crate::llm::RichMessage;
    use crate::llm::stub::SequenceLlm;
    let mut two = tool_call_response("c-1", "echo first");
    two.tool_calls.push(
        tool_call_response("c-2", "sleep forever")
            .tool_calls
            .remove(0),
    );
    let responses = vec![two, end_turn_response("OK")];
    let calls = Arc::new(AtomicU64::new(0));
    let (ntx, _nrx) = tokio::sync::mpsc::channel(16);
    let runner = TaskRunner::with_llm(Arc::new(SequenceLlm::new(responses)))
        .with_tools(vec![Arc::new(FirstThenHang {
            calls: calls.clone(),
        })])
        .with_tools_policy(vec![])
        .with_pending_approvals(empty_pending_approvals())
        .with_sandbox_enforcing(true)
        .with_notifier(ntx.clone())
        .with_decision_store(Arc::new(Fixed(Some(Settled::Allow))))
        .with_hitl_timeout_secs(30)
        .with_iteration_ceiling(3);
    runner
        .register_client_notifier("t-cancel-batch", ntx, false)
        .await;
    let mut spec = loop_spec("do both");
    spec.task_id = Some("t-cancel-batch".into());
    let runner = Arc::new(runner);
    let r2 = runner.clone();
    let handle = tokio::spawn(async move { r2.run_sync(spec).await });

    // Wait until the second call is parked, then cancel.
    for _ in 0..200 {
        if calls.load(Ordering::Relaxed) >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        calls.load(Ordering::Relaxed),
        2,
        "second call never started"
    );
    runner.cancel("t-cancel-batch").await.expect("cancel");
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("a cancelled turn must settle promptly")
        .expect("join");
    assert!(matches!(outcome, TaskOutcome::Cancelled(_)), "{outcome:?}");

    let store = runner.conversations.lock().unwrap();
    let h = store
        .map
        .get("t-cancel-batch")
        .expect("a cancelled turn is remembered");
    assert_eq!(h.len(), 3, "user, marker, ledger: {h:?}");
    match &h[2] {
        RichMessage::TurnLedger { memory, .. } => {
            assert!(
                !memory.narrative_only,
                "the completed call is on the record"
            );
            assert_eq!(
                memory.tools.len(),
                1,
                "only the completed call: {:?}",
                memory.tools
            );
            assert_eq!(memory.tools[0].tool, "bash");
            assert_eq!(memory.tools[0].target, "echo first");
            assert_eq!(
                memory.tools[0].status,
                crate::turn_ledger::ToolMemoryStatus::Ok
            );
        }
        other => panic!("expected TurnLedger, got {other:?}"),
    }
    drop(store);
    assert!(
        runner.partial_ledgers.lock().unwrap().is_empty(),
        "partial ledger slot must be taken when the turn ends"
    );
}
