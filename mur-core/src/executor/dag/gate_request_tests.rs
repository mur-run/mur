//! What a gated step asks a person to approve (#3318): the text that will run,
//! and an approval that then works for every kind of step.

use super::*;
use mur_common::channel::EventKind;
use mur_common::hitl::{HitlRequest, RiskTier, Unanswered};

fn gated(command: Option<&str>, intent: Option<&str>) -> Procedure {
    Procedure {
        variables: vec![],
        steps: vec![ProcedureStep {
            id: Some("s0".into()),
            description: "Run the tests".into(),
            command: command.map(Into::into),
            intent: intent.map(Into::into),
            risk: Some(RiskTier::Destructive),
            ..Default::default()
        }],
    }
}

/// Run `proc` over a fresh channel; its outcome and the requests it wrote.
async fn run(proc: &Procedure, opts: DagExecOptions<'_>) -> (PipelineOutput, Vec<HitlRequest>) {
    let tmp = tempfile::tempdir().unwrap();
    crate::channel_writer::plant_writer_identity(tmp.path());
    let svc = ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_workflow("wf", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    let opts = DagExecOptions {
        channel_id: Some(ch.id.clone()),
        run_id: "run-1".into(),
        ..opts
    };
    let out = execute_dag(tmp.path(), "wf", proc, &opts).await.unwrap();
    let asked = svc
        .load_events(&ch.id)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == EventKind::HitlRequest)
        .map(|e| serde_json::from_value(e.payload).unwrap())
        .collect();
    (out, asked)
}

/// `{{input}}` with nothing piped in becomes an empty quoted string, so the
/// template `rm -rf {{input}}/{{dir}}` deletes from `/`. The person must see that.
#[tokio::test]
async fn the_request_carries_the_command_as_it_will_run() {
    let opts = DagExecOptions {
        hitl_unanswered: Some(Unanswered::Defer),
        variables: vec![("dir".into(), "data".into())],
        ..Default::default()
    };
    let (_, asked) = run(&gated(Some("rm -rf {{input}}/{{dir}}"), None), opts).await;
    assert_eq!(asked.len(), 1);
    // Nothing is quoted as `''` in a Unix shell (Git Bash too) and `""` in cmd.
    let command = &asked[0].tool_input["command"];
    let filled_in = ["rm -rf ''/data", "rm -rf \"\"/data"];
    assert!(filled_in.iter().any(|c| command == c), "{command}");
}

/// The pin was checked again under the shell's tool name, whatever the step
/// was, so an approved step without a command always ended in `hitl_drift`.
#[tokio::test]
async fn an_approved_step_without_a_command_is_not_refused_as_drift() {
    for intent in [Some("tidy the changelog"), None] {
        let opts = DagExecOptions {
            yes: true,
            // `--yes` answers only a gate that waits; one that defers parks.
            hitl_unanswered: Some(Unanswered::Wait),
            ..Default::default()
        };
        let (out, _) = run(&gated(None, intent), opts).await;
        assert_eq!(out.exit_code, 0, "{intent:?}: {:?}", out.output_text);
    }
}
