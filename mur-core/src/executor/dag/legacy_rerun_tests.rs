//! #2954: a `--rerun` dispatches exactly the steps it names, even on a run
//! recorded before delegations wrote a `ToolResult`. Such a run left only
//! each delegation's `Delegation` event and the member's reply `Message`;
//! read as "no result", every delegation of the run was dispatched again.

use super::*;
use mur_channel::ChannelService;
use mur_common::channel::{ChannelActor, EventKind};

const RUN: &str = "run-legacy";

fn delegate(id: &str, deps: &[&str]) -> ProcedureStep {
    ProcedureStep {
        id: Some(id.to_string()),
        description: format!("step {id}"),
        depends_on: deps.iter().map(|d| d.to_string()).collect(),
        delegate_to: Some("absent-member".to_string()),
        ..Default::default()
    }
}

/// A channel holding what a pre-#2954 build recorded for delegate step
/// `sid`: its `Delegation` under the legacy key and, when `reply` is set,
/// the member's reply under the same task id.
fn plant_legacy_delegation(
    home: &std::path::Path,
    svc: &ChannelService,
    cid: &str,
    sid: &str,
    reply: Option<&str>,
) {
    let ct = format!("ct-{sid}");
    let payload =
        mur_channel::service::delegation_payload(cid, "absent-member", &ct, Some(sid), Some(RUN));
    crate::channel_writer::append_as_writer(
        svc,
        home,
        cid,
        crate::channel_writer::Authorship::system(),
        EventKind::Delegation,
        payload,
        Some(idem_key(cid, RUN, sid, &format!("delegate#{ct}"))),
    )
    .unwrap();
    if let Some(text) = reply {
        svc.append(
            cid,
            ChannelActor::Agent {
                id: "absent-member".into(),
            },
            EventKind::Message,
            serde_json::json!({ "text": text, "task_id": ct }),
            None,
        )
        .unwrap();
    }
}

fn setup(home: &std::path::Path) -> (ChannelService, String) {
    crate::channel_writer::plant_writer_identity(home);
    let svc = ChannelService::open(home).unwrap();
    let ch = svc
        .create_for_workflow("legacy-wf", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    (svc, ch.id)
}

fn opts(cid: &str, rerun: &[&str]) -> DagExecOptions<'static> {
    DagExecOptions {
        channel_id: Some(cid.to_string()),
        run_id: RUN.into(),
        yes: true,
        rerun: rerun.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

fn delegations(svc: &ChannelService, cid: &str) -> Vec<String> {
    svc.load_events(cid)
        .unwrap()
        .iter()
        .filter(|e| e.kind == EventKind::Delegation)
        .filter_map(|e| e.payload["goal"].as_str().map(str::to_string))
        .collect()
}

/// Rerunning `c` of a legacy a → b → c run dispatches `c` alone, and hands
/// it `b`'s recorded reply.
#[tokio::test]
async fn rerun_of_a_legacy_run_dispatches_only_the_named_step() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (svc, cid) = setup(tmp.path());
    plant_legacy_delegation(tmp.path(), &svc, &cid, "a", Some("reply-of-a"));
    plant_legacy_delegation(tmp.path(), &svc, &cid, "b", Some("reply-of-b-77"));
    plant_legacy_delegation(tmp.path(), &svc, &cid, "c", Some("reply-of-c"));
    let procedure = Procedure {
        variables: vec![],
        steps: vec![
            delegate("a", &[]),
            delegate("b", &["a"]),
            delegate("c", &["b"]),
        ],
    };

    let _ = execute_dag(tmp.path(), "legacy-wf", &procedure, &opts(&cid, &["c"])).await;

    let goals = delegations(&svc, &cid);
    let fresh = &goals[3..];
    assert_eq!(fresh.len(), 1, "only c is dispatched again; got {fresh:?}");
    assert!(fresh[0].contains("step c"), "{fresh:?}");
    assert!(
        fresh[0].contains("reply-of-b-77"),
        "c gets b's recorded reply: {fresh:?}"
    );
}

/// A step the rerun did not name, with no record that it ever finished,
/// fails the rerun unrun instead of being dispatched behind the operator's
/// back.
#[tokio::test]
async fn rerun_refuses_an_unnamed_step_with_no_recorded_success() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (svc, cid) = setup(tmp.path());
    // a was delegated but never answered: no evidence it finished.
    plant_legacy_delegation(tmp.path(), &svc, &cid, "a", None);
    plant_legacy_delegation(tmp.path(), &svc, &cid, "b", Some("reply-of-b"));
    let procedure = Procedure {
        variables: vec![],
        steps: vec![delegate("a", &[]), delegate("b", &["a"])],
    };

    let out = execute_dag(tmp.path(), "legacy-wf", &procedure, &opts(&cid, &["b"])).await;

    assert!(
        !matches!(&out, Ok(o) if o.status == PipelineStatus::Success),
        "the rerun cannot succeed on an unfinished upstream"
    );
    assert_eq!(
        delegations(&svc, &cid).len(),
        2,
        "nothing is dispatched: a is not named, b waits on a"
    );
}

/// A plain resume (no `--rerun`) still dispatches a step with no recorded
/// success: the guard is the rerun's, not the resume cursor's.
#[tokio::test]
async fn plain_resume_still_runs_an_unfinished_step() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (svc, cid) = setup(tmp.path());
    plant_legacy_delegation(tmp.path(), &svc, &cid, "a", Some("reply-of-a"));
    plant_legacy_delegation(tmp.path(), &svc, &cid, "b", None);
    let procedure = Procedure {
        variables: vec![],
        steps: vec![delegate("a", &[]), delegate("b", &["a"])],
    };

    let _ = execute_dag(tmp.path(), "legacy-wf", &procedure, &opts(&cid, &[])).await;

    let goals = delegations(&svc, &cid);
    assert_eq!(goals.len(), 3, "a is skipped, b runs again: {goals:?}");
    assert!(goals[2].contains("reply-of-a"), "{goals:?}");
}
