//! What a turn leaves in the agent's telemetry file, and whether its lines
//! can be put back together.
//!
//! Two things have to hold for "how did this turn go" to be answerable from
//! the file: every model call writes a usage line (tokens, the prompt-cache
//! split, how long it took), and the tool spans of a turn carry the same id
//! as its model calls.

use super::*;
use crate::hooks::TelemetryEmitter;
use mur_common::telemetry::{MUR_HOOK_PHASE, MUR_TASK_ID};

const TURN: &str = "t-turn-telemetry";

fn loop_runner(responses: Vec<crate::llm::LlmResponse>) -> TaskRunner {
    TaskRunner::with_llm(Arc::new(crate::llm::stub::SequenceLlm::new(responses)))
        .with_tools(vec![Arc::new(CountingBashTool::default())])
        .with_tools_policy(vec![mur_common::agent::ToolRule {
            pattern: "*".into(),
            policy: mur_common::agent::ToolPolicy::Allow,
            risk: None,
            bypass_builtin_tier_floor: Default::default(),
        }])
        .with_pending_approvals(empty_pending_approvals())
        .with_notifier(tokio::sync::mpsc::channel(16).0)
        .with_hitl_timeout_secs(1)
        .with_iteration_ceiling(6)
}

fn turn_spec() -> TaskSpec {
    TaskSpec {
        task_id: Some(TURN.into()),
        ..loop_spec("telemetry")
    }
}

/// The agentic loop is the path every production turn takes
/// (`pending_approvals` is always set there), and it sent no `LlmCall`: the
/// only emit sat in the single-call path. So no agent has ever written a
/// per-call usage line, and `mur agent stats` reports zero calls.
#[tokio::test]
async fn each_model_call_of_the_agentic_loop_emits_a_usage_event() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Event>(16);
    let runner = loop_runner(vec![
        tool_call_response("c-1", "echo hi"),
        end_turn_response("done"),
    ])
    .with_llm_telemetry(Some(tx), "my-gw");

    let outcome = runner.run_sync(turn_spec()).await;
    assert!(matches!(outcome, TaskOutcome::Completed(_)), "{outcome:?}");

    let mut calls = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let Event::LlmCall {
            task_id,
            model,
            input_tokens,
            output_tokens,
            provider,
            ..
        } = ev
        {
            calls.push((task_id, model, input_tokens, output_tokens, provider));
        }
    }
    let one = (
        TURN.to_string(),
        "test".to_string(),
        5,
        5,
        "my-gw".to_string(),
    );
    assert_eq!(calls, vec![one.clone(), one], "one usage event per call");
}

/// The third place a turn calls the model: when a guard stops the loop, one
/// more call asks for a summary. It is billed like any other, so it has to
/// leave a usage event too. Here the iteration ceiling is 1: one loop call,
/// then the summary.
#[tokio::test]
async fn the_closing_summary_of_a_stopped_turn_emits_a_usage_event() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Event>(16);
    let runner = loop_runner(vec![
        tool_call_response("c-1", "echo hi"),
        end_turn_response("summary"),
    ])
    .with_iteration_ceiling(1)
    .with_llm_telemetry(Some(tx), "my-gw");

    let outcome = runner.run_sync(turn_spec()).await;
    assert!(matches!(outcome, TaskOutcome::Completed(_)), "{outcome:?}");

    let mut calls = 0;
    while let Ok(ev) = rx.try_recv() {
        if let Event::LlmCall { task_id, .. } = ev {
            assert_eq!(task_id, TURN);
            calls += 1;
        }
    }
    assert_eq!(calls, 2, "the loop call and the summary call");
}

/// Records every span event the hook chain emits.
#[derive(Default)]
struct Spans(Mutex<Vec<serde_json::Value>>);

#[async_trait::async_trait]
impl TelemetryEmitter for Spans {
    async fn emit_span_event(&self, _name: &str, attrs: serde_json::Value) {
        self.0.lock().unwrap().push(attrs);
    }
}

/// The hook spans of a turn carried the id of the process (`run_id`, made
/// once at boot), while its model calls carry the turn's id. The two could
/// not be joined: of a month's tool spans and model calls on one machine,
/// none shared an id.
#[tokio::test]
async fn the_hook_spans_of_a_turn_carry_the_turns_id() {
    let spans = Arc::new(Spans::default());
    let mut ctx = HookCtx::for_test_with_home(std::path::PathBuf::from("."), 0);
    ctx.run_id = "supervisor-boot".into();
    ctx.telemetry = spans.clone();
    let chain = Arc::new(HookChain::new(vec![Arc::new(
        crate::hooks::telemetry::TelemetryHook::new(),
    )]));
    let runner = loop_runner(vec![
        tool_call_response("c-1", "echo hi"),
        end_turn_response("done"),
    ])
    .with_hook_chain(chain, ctx, CancellationToken::new());

    let outcome = runner.run_sync(turn_spec()).await;
    assert!(matches!(outcome, TaskOutcome::Completed(_)), "{outcome:?}");

    let spans = spans.0.lock().unwrap();
    let ids_of = |phase: &str| -> Vec<String> {
        spans
            .iter()
            .filter(|s| s[MUR_HOOK_PHASE] == phase)
            .map(|s| s[MUR_TASK_ID].as_str().unwrap_or_default().to_string())
            .collect()
    };
    for phase in ["PromptSubmit", "PreToolUse", "PostToolUse"] {
        assert_eq!(ids_of(phase), [TURN], "{phase}: {spans:?}");
    }
}
