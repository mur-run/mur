//! Two windows' turns overlapping on ONE runner each reach their own client
//! with their own effort (PR #2795 review: the task-local was only tested in
//! isolation, never through `run_sync`).

use super::*;
use crate::llm::{LlmClient, LlmError, LlmRequest, LlmResponse};
use mur_common::llm::Effort;

/// Which client answered, and the effort its request carried.
type Seen = Arc<Mutex<Vec<(&'static str, Option<Effort>)>>>;

/// Answers with its own name and records the effort each request carried.
/// Waits on `gate` so both turns are provably in flight at once.
struct Recording {
    name: &'static str,
    seen: Seen,
    gate: Arc<tokio::sync::Barrier>,
}

#[async_trait::async_trait]
impl LlmClient for Recording {
    async fn generate(&self, req: LlmRequest) -> Result<LlmResponse, LlmError> {
        self.gate.wait().await;
        self.seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((self.name, req.effort));
        Ok(end_turn_response(self.name))
    }

    fn model_name(&self) -> &str {
        self.name
    }
}

fn reply(outcome: &TaskOutcome) -> String {
    let TaskOutcome::Completed(task) = outcome else {
        panic!("expected Completed, got {outcome:?}")
    };
    task.messages
        .last()
        .unwrap()
        .parts
        .iter()
        .filter_map(|p| match p {
            MessagePart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_turns_each_run_on_their_own_session_choice() {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    // Two parties: only the two session clients take part. The agent's own
    // client must never be called — if it were, it would hang the test on
    // the barrier rather than pass it.
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    let mk = |name| -> Arc<dyn LlmClient> {
        Arc::new(Recording {
            name,
            seen: seen.clone(),
            gate: gate.clone(),
        })
    };
    let runner =
        Arc::new(TaskRunner::with_llm(mk("agent-default")).with_effort(Some(Effort::Medium)));

    let turn = |client: Arc<dyn LlmClient>, effort, id: &str| {
        let mut spec = user_turn("hi", id, None);
        spec.session_override = Some(crate::task_runner::turn_override::TurnOverride {
            client: Some(client),
            effort: Some(effort),
        });
        let r = runner.clone();
        tokio::spawn(async move { r.run_sync(spec).await })
    };
    let a = turn(mk("window-a"), Effort::Low, "task-a");
    let b = turn(mk("window-b"), Effort::Xhigh, "task-b");
    let (a, b) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        (a.await.unwrap(), b.await.unwrap())
    })
    .await
    .expect("both turns must reach their session clients concurrently");

    assert_eq!(reply(&a), "window-a");
    assert_eq!(reply(&b), "window-b");
    let mut seen = seen.lock().unwrap().clone();
    seen.sort_by_key(|(n, _)| *n);
    assert_eq!(
        seen,
        vec![
            ("window-a", Some(Effort::Low)),
            ("window-b", Some(Effort::Xhigh))
        ]
    );
    // And neither leaked into the runner: a plain turn is back on the agent's.
    assert_eq!(runner.effort(), Some(Effort::Medium));
}
