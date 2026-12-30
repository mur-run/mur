//! A refused terminal input across whole turns: what else its response would
//! have typed, and what a turn that was stopped leaves for the next one.

use super::startup_waiver::waiver;
use super::*;
use crate::hitl::HitlDecision;
use crate::hitl::store::{DecisionStore, Settled, chat_action_hash};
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
/// Runs a program MUR does not read.
const SCRIPT: &str = "python3 reboot.py";
const RM: &str = "rm -rf scratch";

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
        Self::of(answers.collect(), no_hitl)
    }

    fn of(answers: Vec<LlmResponse>, no_hitl: bool) -> Self {
        let ran = Arc::new(AtomicU64::new(0));
        let approvals = empty_pending_approvals();
        let (tx, asked) = tokio::sync::mpsc::channel(64);
        let runner = TaskRunner::with_llm(Arc::new(SequenceLlm::new(answers)))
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
    let mut a = Agent::new(&[&[LS, DATE, SCRIPT, REBOOT]], true);
    let turn = a.start("t1", None);
    let asked = a.question().await;
    assert_eq!(asked.len(), 1, "--no-hitl settles the rest: {asked:?}");
    a.answer(&asked[0].1, false, CLI_SURFACE).await;
    let out = turn.await.expect("join");
    assert!(denied(&out), "{out:?}");
    assert_eq!(a.ran(), 1, "only `date` runs");
}

/// A script asks after the no even when `--no-hitl` settled it before.
#[tokio::test]
async fn a_script_no_hitl_settles_asks_after_a_no() {
    const DELETES: &str = "python3 -c \"import shutil; shutil.rmtree('x')\"";
    let mut a = Agent::new(&[&[DELETES], &[REBOOT], &[DELETES]], true);
    let first = a.start("t1", None);
    assert_eq!(a.question().await[0].0, REBOOT);
    assert_eq!(a.ran(), 1, "--no-hitl runs it while nothing is refused");
    a.stop("t1", first).await;
    let next = a.start("t2", Some("t1"));
    assert_eq!(a.question().await[0].0, DELETES);
    a.stop("t2", next).await;
    assert_eq!(a.ran(), 1);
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

/// A yes given just before the stop does not end a hold: the stop is a no.
#[tokio::test]
async fn a_stop_holds_the_reviewer_even_after_a_yes() {
    for held_before in [false, true] {
        let mut a = Agent::new(&[&[LS, REBOOT]], false);
        if held_before {
            a.runner.denial_ledger.hold_reviewer("t0");
        }
        let turn = a.start("t1", Some("t0"));
        let asked = a.question().await;
        a.answer(&asked[0].1, true, CLI_SURFACE).await;
        a.stop("t1", turn).await;
        let held = a.runner.denial_ledger.reviewer_held("t1");
        assert!(held, "held before: {held_before}");
    }
}

/// Refuses [`RM`], as a person did earlier.
struct RefusedRm;

#[async_trait::async_trait]
impl DecisionStore for RefusedRm {
    async fn lookup(&self, hash: &str) -> Option<Settled> {
        let rm = chat_action_hash("bash", &json!({ "command": RM }), "");
        (hash == rm).then_some(Settled::Deny)
    }
    async fn record(&self, _r: mur_common::hitl::HitlResponse) {}
}

/// Nobody is asked about a call that was refused earlier, so the stop is no
/// answer to it. The refusal still counts.
#[tokio::test]
async fn a_stop_keeps_the_refusals_nobody_was_asked_about() {
    let mut a = Agent::new(&[&[RM, LS]], false);
    let runner = Arc::into_inner(a.runner).expect("not shared yet");
    a.runner = Arc::new(runner.with_decision_store(Arc::new(RefusedRm)));
    let turn = a.start("t1", None);
    assert_eq!(a.question().await.len(), 1, "only the input is asked about");
    a.stop("t1", turn).await;
    let open = a.runner.denial_ledger.open("t1");
    assert_eq!(open.len(), 2, "{open:?}");
    assert!(open.iter().any(|r| r.lifts_others), "{open:?}");
}

/// Some servers send no call ids, or the same one twice.
#[tokio::test]
async fn an_answer_counts_only_for_its_own_call() {
    for id in ["", "same"] {
        let mut same = response(&[RM, DATE, REBOOT]);
        for call in &mut same.tool_calls {
            call.call_id = id.into();
        }
        let mut a = Agent::of(vec![same], false);
        let turn = a.start("t1", None);
        let asked = a.question().await;
        assert_eq!(asked.len(), 2, "{asked:?}");
        a.answer(&asked[0].1, false, CLI_SURFACE).await;
        a.answer(&asked[1].1, true, CLI_SURFACE).await;
        let out = turn.await.expect("join");
        assert!(denied(&out), "{out:?}");
        assert_eq!(a.ran(), 0, "the refused call is the first one");
    }
}
