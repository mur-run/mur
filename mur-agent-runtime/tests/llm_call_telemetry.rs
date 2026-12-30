//! #1813: a production-wired `TaskRunner` leaves a per-call usage line in the
//! agent's telemetry file, labelled with the provider it was built for.

use httpmock::prelude::*;
use mur_agent_runtime::llm::RequestIntent;
use mur_agent_runtime::llm::ollama::OllamaClient;
use mur_agent_runtime::task_runner::{TaskOutcome, TaskRunner, TaskSpec};
use mur_agent_runtime::telemetry_writer::TelemetryWriter;
use mur_common::a2a::{Message, MessagePart};
use serde_json::{Value, json};
use std::sync::Arc;
use tempfile::TempDir;

fn spec() -> TaskSpec {
    TaskSpec {
        cwd: None,
        input: Message {
            role: "user".into(),
            parts: vec![MessagePart::Text { text: "hi".into() }],
        },
        context_task_id: None,
        task_id: None,
        active_fleet: None,
        active_team: None,
        intent: RequestIntent::Interactive,
        output_artifact_path: None,
        attended: true,
        deadline_secs: None,
        tool_allowlist: None,
        consult_scope: None,
        session_override: None,
        channel: None,
    }
}

/// Run one turn against a mock model on a runner wired to a real telemetry
/// writer, and return the usage line it left in the agent's telemetry file.
/// `wire` adds whatever else the test's runner needs.
async fn usage_line_of(spec: TaskSpec, wire: impl FnOnce(TaskRunner) -> TaskRunner) -> String {
    let server = MockServer::start_async().await;
    let _mock = server
        .mock_async(|when, then| {
            when.method(POST).path("/api/chat");
            then.status(200).json_body(json!({
                "model": "llama3.2",
                "message": {"role": "assistant", "content": "OK"},
                "prompt_eval_count": 5,
                "eval_count": 3,
                "done": true
            }));
        })
        .await;

    let tmp = TempDir::new().unwrap();
    let (writer, _notif_rx) =
        TelemetryWriter::new(tmp.path().to_path_buf(), "agent_a".into(), "uuid-x".into())
            .await
            .unwrap();

    // The same call `build_provider_runner` makes: the writer's own sender,
    // plus the provider id from the registry entry.
    let client = Arc::new(OllamaClient::new(server.base_url(), "llama3.2".into()));
    let runner =
        wire(TaskRunner::with_llm(client).with_llm_telemetry(Some(writer.sender()), "my-gw"));
    match runner.run_sync(spec).await {
        TaskOutcome::Completed(_) => {}
        other => panic!("expected Completed, got {other:?}"),
    }
    writer.flush().await;

    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let path = tmp.path().join(format!("{today}.jsonl"));
    let mut line = None;
    for _ in 0..20 {
        if let Ok(c) = std::fs::read_to_string(&path) {
            line = c
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .find(|v| v.to_string().contains("gen_ai.usage.input_tokens"));
            if line.is_some() {
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    line.unwrap_or_else(|| panic!("no LlmCall line in {}", path.display()))
        .to_string()
}

#[tokio::test]
async fn a_model_call_lands_in_the_telemetry_file_with_its_provider() {
    let text = usage_line_of(spec(), |runner| runner).await;
    assert!(
        text.contains("\"gen_ai.provider.name\":\"my-gw\""),
        "{text}"
    );
    assert!(text.contains("\"gen_ai.usage.input_tokens\":5"), "{text}");
    assert!(text.contains("\"gen_ai.usage.output_tokens\":3"), "{text}");
    assert!(
        !text.contains("cost_usd"),
        "no price is known, so the key must be absent, not 0.0: {text}"
    );
}

/// The path every production turn takes. `build_provider_runner` always sets
/// `pending_approvals`, and a runner that has them runs the agentic loop. The
/// test above leaves them unset, so it covers the single-call path only, and
/// that was the only path that sent an `LlmCall`: no agent wrote a usage line.
#[tokio::test]
async fn a_model_call_of_the_agentic_loop_lands_in_the_telemetry_file() {
    let approvals: mur_agent_runtime::hitl::HitlApprovals =
        Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
    let turn = TaskSpec {
        task_id: Some("t-usage".into()),
        ..spec()
    };
    let text = usage_line_of(turn, |runner| runner.with_pending_approvals(approvals)).await;
    assert!(
        text.contains("\"gen_ai.provider.name\":\"my-gw\""),
        "{text}"
    );
    assert!(text.contains("\"gen_ai.usage.input_tokens\":5"), "{text}");
    assert!(text.contains("\"gen_ai.usage.output_tokens\":3"), "{text}");
    assert!(text.contains("\"mur.task.id\":\"t-usage\""), "{text}");
    assert!(text.contains("\"latency_ms\":"), "{text}");
}
