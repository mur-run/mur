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
    // How this platform's shell writes nothing: `''`, or `""` in cmd.
    let nothing = mur_common::pipeline::inject_input("{{input}}", None);
    assert_eq!(
        asked[0].tool_input["command"],
        format!("rm -rf {nothing}/data")
    );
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

/// A step with no command and no intent is approved by its description, so an
/// approval must not outlive a rewording. Beside a command it is only a note.
#[tokio::test]
async fn a_description_is_pinned_only_when_it_is_what_is_approved() {
    for (command, intent, pinned) in [
        (None, None, true),
        (None, Some(" "), true),
        (None, Some("tidy the changelog"), false),
        (Some("true"), None, false),
    ] {
        let mut pins = Vec::new();
        for description in ["Release 1.0", "Release 2.0"] {
            let mut proc = gated(command, intent);
            proc.steps[0].description = description.into();
            let opts = DagExecOptions {
                hitl_unanswered: Some(Unanswered::Defer),
                ..Default::default()
            };
            let (_, asked) = run(&proc, opts).await;
            assert_eq!(asked.len(), 1);
            let r = &asked[0];
            // Each run has its own channel; pin both under one to compare them.
            pins.push(crate::hitl::pin::action_hash(
                &r.tool_name,
                &r.tool_input,
                "c",
                "s0",
                "mur",
            ));
        }
        assert_eq!(pins[0] != pins[1], pinned, "{command:?} {intent:?}");
    }
}
