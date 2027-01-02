//! What a channel approval shows is what runs, and it releases nothing else.
//!
//! Unix-only: the steps are POSIX shell.

use super::*;
use mur_common::channel::EventKind;
use mur_common::hitl::{HitlRequest, HitlResponse, Unanswered};

struct Fixture {
    tmp: tempfile::TempDir,
    cid: String,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::TempDir::new().unwrap();
        crate::channel_writer::plant_writer_identity(tmp.path());
        let cid = ChannelService::open(tmp.path())
            .unwrap()
            .create_for_workflow("approval-wf", mur_channel::service::ChannelOwner::Legacy)
            .unwrap()
            .id;
        Self { tmp, cid }
    }

    async fn run(&self, run_id: &str, step: &ProcedureStep, word: &str, piped: &str) {
        let opts = DagExecOptions {
            channel_id: Some(self.cid.clone()),
            run_id: run_id.into(),
            hitl_unanswered: Some(Unanswered::Defer),
            variables: vec![("word".into(), word.into())],
            input: Some(PipelineOutput {
                workflow_id: "before".into(),
                status: PipelineStatus::Success,
                output_text: Some(piped.into()),
                output_data: None,
                exit_code: 0,
                duration_ms: 0,
                tokens_used: 0,
            }),
            ..Default::default()
        };
        let mut tried = StepTry::default();
        execute_step(step, &opts, 0, &mut tried, self.tmp.path()).await;
    }

    fn payloads(&self, kind: EventKind) -> Vec<serde_json::Value> {
        ChannelService::open(self.tmp.path())
            .unwrap()
            .load_events(&self.cid)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == kind)
            .map(|e| e.payload)
            .collect()
    }

    fn requests(&self) -> Vec<HitlRequest> {
        self.payloads(EventKind::HitlRequest)
            .into_iter()
            .map(|p| serde_json::from_value(p).unwrap())
            .collect()
    }

    fn approve_last(&self) {
        let req = self.requests().pop().unwrap();
        crate::channel_writer::append_as_writer(
            &ChannelService::open(self.tmp.path()).unwrap(),
            self.tmp.path(),
            &self.cid,
            crate::channel_writer::Authorship::local_human(),
            EventKind::HitlResponse,
            serde_json::to_value(HitlResponse {
                reviewer_verdict: None,
                hitl_id: req.hitl_id,
                action_hash: req.action_hash,
                allow: true,
                reason: "test".into(),
                surface: "cli".into(),
                issued_at: Some(chrono::Utc::now()),
                label: None,
            })
            .unwrap(),
            None,
        )
        .unwrap();
    }
}

fn step(command: Option<String>) -> ProcedureStep {
    ProcedureStep {
        id: Some("s0".into()),
        description: "needs a person".into(),
        command,
        needs_approval: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn channel_approval_covers_the_command_that_runs() {
    let f = Fixture::new();
    let log = f.tmp.path().join("ran");
    let s = step(Some(format!(
        "echo {{{{word}}}} {{{{input}}}} >> '{}'",
        log.display()
    )));
    let ran = || std::fs::read_to_string(&log).unwrap_or_default();

    f.run("r1", &s, "one", "two; x").await;
    let asked = f.requests().pop().unwrap();
    let shown = asked.tool_input["command"].as_str().unwrap();
    assert!(shown.starts_with("echo one 'two; x' >> "), "{shown}");
    assert_eq!(ran(), "", "nothing runs before the answer");

    f.approve_last();
    f.run("r2", &s, "one", "two; x").await;
    assert_eq!(ran(), "one two; x\n", "the approved command runs");
    assert_eq!(f.requests().len(), 1, "and is not asked again");

    // Same template, another value: nobody has approved that command.
    f.run("r3", &s, "other", "two; x").await;
    f.run("r4", &s, "one", "other").await;
    assert_eq!(ran(), "one two; x\n");
    assert_eq!(f.requests().len(), 3);
}

/// The check before execution named every action `sh`, so an approved step
/// without a command was always refused as drift.
#[tokio::test]
async fn channel_approval_releases_a_step_without_a_command() {
    let f = Fixture::new();
    let s = step(None);
    f.run("r1", &s, "", "").await;
    assert!(f.payloads(EventKind::ToolResult).is_empty());
    f.approve_last();
    f.run("r2", &s, "", "").await;
    let results = f.payloads(EventKind::ToolResult);
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0]["success"], true);
}
