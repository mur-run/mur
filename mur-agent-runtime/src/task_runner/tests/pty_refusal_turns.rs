//! A refused terminal input across whole turns: what else its response would
//! have typed, and what a turn that was stopped leaves for the next one.

use super::startup_waiver::waiver;
use super::*;
use crate::hitl::HitlDecision;
use crate::llm::{LlmResponse, ToolCallResult, stub::SequenceLlm};
use mur_common::hitl::surface::{AUTO_SURFACE, CLI_SURFACE};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::mpsc::Receiver;
use tokio::task::JoinHandle;

const LS: &str = "mur pty send prod-9f31c2ab ls Enter";
const REBOOT: &str = "mur pty send prod-9f31c2ab 'sudo reboot' Enter";
/// Counts one run; types into no terminal.
const DATE: &str = "date";

/// One response of the model that runs `cmds`, with call ids `c0`, `c1`, …
fn response(cmds: &[&str]) -> LlmResponse {
    let call = |(i, cmd): (usize, &&str)| ToolCallResult {
        call_id: format!("c{i}"),
        tool_name: "bash".into(),
        input: json!({ "command": cmd }),
    };
    LlmResponse {
        tool_calls: cmds.iter().enumerate().map(call).collect(),
        ..tool_call_response("", "")
    }
}

struct Agent {
    runner: Arc<TaskRunner>,
    /// How many commands ran.
    ran: Arc<AtomicU64>,
    asked: Receiver<Value>,
    approvals: HitlApprovals,
}

impl Agent {
    /// Its model answers each request with the next of `responses`.
    fn new(responses: &[&[&str]], no_hitl: bool) -> Self {
        let answers = responses.iter().map(|cmds| match cmds {
            [] => end_turn_response("done"),
            cmds => response(cmds),
        });
        let ran = Arc::new(AtomicU64::new(0));
        let approvals = empty_pending_approvals();
        let (tx, asked) = tokio::sync::mpsc::channel(64);
        let runner = TaskRunner::with_llm(Arc::new(SequenceLlm::new(answers.collect())))
            .with_tools(vec![Arc::new(CountingBashTool {
                calls: ran.clone(),
                seen_task: Default::default(),
            })])
            .with_tools_policy(vec![mur_common::agent::ToolRule {
                pattern: "bash".into(),
                policy: mur_common::agent::ToolPolicy::Allow,
                risk: None,
                bypass_builtin_tier_floor: Default::default(),
            }])
            .with_pending_approvals(approvals.clone())
            .with_notifier(tx)
            .with_sandbox_enforcing(true)
            .with_iteration_ceiling(3);
        if no_hitl {
            runner.attach_startup_waiver(waiver());
        }
        Self {
            runner: Arc::new(runner),
            ran,
            asked,
            approvals,
        }
    }

    fn start(&self, id: &str, parent: Option<&str>) -> JoinHandle<TaskOutcome> {
        let (runner, spec) = (self.runner.clone(), user_turn("go", id, parent));
        tokio::spawn(async move { runner.run_sync(spec).await })
    }

    /// The calls of the next question: `(command, hitl id)`.
    async fn question(&mut self) -> Vec<(String, String)> {
        let next = async {
            loop {
                let n = self.asked.recv().await.expect("open");
                if n["method"] == "tool/approval_needed" {
                    return n["params"]["calls"].as_array().expect("calls").clone();
                }
            }
        };
        let calls = tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .expect("a question");
        let text = |v: &Value| v.as_str().expect("text").to_owned();
        calls
            .iter()
            .map(|c| (text(&c["tool_input"]["command"]), text(&c["hitl_id"])))
            .collect()
    }

    async fn answer(&self, id: &str, allow: bool, surface: &str) {
        let waiting = self.approvals.lock().await.remove(id).expect("waiting");
        let _ = waiting.send(HitlDecision {
            release: None,
            allow,
            reason: None,
            surface: Some(surface.into()),
            awaiting_human: false,
            refusal_code: None,
        });
    }

    async fn stop(&self, id: &str, turn: JoinHandle<TaskOutcome>) {
        self.runner.cancel(id).await.expect("cancel");
        let out = turn.await.expect("join");
        assert!(matches!(out, TaskOutcome::Cancelled(_)), "{out:?}");
    }

    fn ran(&self) -> u64 {
        self.ran.load(Ordering::Relaxed)
    }
}

/// Did the turn end because a person said no?
fn denied(out: &TaskOutcome) -> bool {
    let TaskOutcome::Failed(t) = out else {
        return false;
    };
    t.error.as_ref().is_some_and(|e| e.code == HITL_DENIED)
}

#[tokio::test]
async fn an_input_no_hitl_settled_is_not_typed_after_a_no_in_the_same_response() {
    let mut a = Agent::new(&[&[LS, DATE, REBOOT]], true);
    let turn = a.start("t1", None);
    let asked = a.question().await;
    assert_eq!(asked.len(), 1, "--no-hitl settles the rest: {asked:?}");
    a.answer(&asked[0].1, false, CLI_SURFACE).await;
    let out = turn.await.expect("join");
    assert!(denied(&out), "{out:?}");
    assert_eq!(a.ran(), 1, "only `date` runs");
}

/// What a client answers from an earlier yes for the terminal is no answer to
/// this input.
#[tokio::test]
async fn an_input_allowed_earlier_is_not_typed_after_a_no_in_the_same_response() {
    for (surface, runs) in [(AUTO_SURFACE, 0), (CLI_SURFACE, 1)] {
        let mut a = Agent::new(&[&[LS, REBOOT]], false);
        let turn = a.start("t1", None);
        let asked = a.question().await;
        a.answer(&asked[0].1, true, surface).await;
        a.answer(&asked[1].1, false, CLI_SURFACE).await;
        let out = turn.await.expect("join");
        assert!(denied(&out), "{out:?}");
        assert_eq!(a.ran(), runs, "{surface}");
    }
}

/// The next message continues the turn before the stopped one, as a client does
/// that never heard how the stopped one ended.
#[tokio::test]
async fn stopping_a_turn_while_it_asks_counts_as_a_no() {
    let mut a = Agent::new(&[&[LS], &[], &[REBOOT], &[LS], &[LS], &[]], true);
    a.start("t1", None).await.expect("join");
    assert_eq!(a.ran(), 1, "--no-hitl types it without asking");

    let stopped = a.start("t2", Some("t1"));
    assert_eq!(a.question().await[0].0, REBOOT);
    a.stop("t2", stopped).await;

    let next = a.start("t3", Some("t1"));
    assert_eq!(a.question().await[0].0, LS);
    a.stop("t3", next).await;
    assert_eq!(a.ran(), 1);

    a.start("another", None).await.expect("join");
    assert_eq!(a.ran(), 2, "another conversation is not asked");
}

/// The gate reads the answers in order, so the second one is still unread when
/// the turn is stopped.
#[tokio::test]
async fn an_answer_given_before_the_stop_counts_as_given() {
    let kept = |a: &Agent| a.runner.denial_ledger.open("t1").len();
    for (allow, refusals) in [(true, 1), (false, 2)] {
        let mut a = Agent::new(&[&[LS, REBOOT]], false);
        let turn = a.start("t1", None);
        let asked = a.question().await;
        a.answer(&asked[1].1, allow, CLI_SURFACE).await;
        a.stop("t1", turn).await;
        assert_eq!(kept(&a), refusals, "{allow}");
    }
}

#[tokio::test]
async fn stopping_a_turn_that_asks_nothing_refuses_nothing() {
    let mut a = Agent::new(&[&[LS], &[]], false);
    let turn = a.start("t1", None);
    let asked = a.question().await;
    a.answer(&asked[0].1, true, CLI_SURFACE).await;
    turn.await.expect("join");
    assert_eq!(a.ran(), 1);
    assert!(a.runner.denial_ledger.open("t1").is_empty());
}
