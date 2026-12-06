//! #2712 (B): a channel turn moved to the background has no client left to
//! persist its reply, so the runtime appends it to the channel itself —
//! signed as the agent, keyed by the task id. A turn that stayed in the
//! foreground writes nothing: its reply is still murmur's to persist.

use super::*;
use crate::protocol::methods::message_send::ChannelContext;
use mur_channel::ChannelService;
use mur_channel::service::ChannelOwner;
use mur_common::channel::{BackgroundEnd, ChannelActor, EventKind};

const AGENT: &str = "smith";

struct Fixture {
    tmp: tempfile::TempDir,
    identity: Arc<mur_common::identity::AgentIdentity>,
    channel: String,
    seq: u64,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    // The channel gate verifies the conversation under this agent's key.
    let identity = Arc::new(mur_common::identity::AgentIdentity::generate());
    identity
        .save(&tmp.path().join("agents").join(AGENT))
        .unwrap();
    let svc = ChannelService::open(tmp.path()).unwrap();
    let channel = svc
        .create_for_agent(AGENT, ChannelOwner::Legacy)
        .unwrap()
        .id;
    let seq = svc
        .append_message(
            &channel,
            ChannelActor::local_human(),
            EventKind::Message,
            "long job",
            None,
        )
        .unwrap()
        .seq;
    Fixture {
        tmp,
        identity,
        channel,
        seq,
    }
}

async fn run(fx: &Fixture, task: &str, background: bool, llm: Arc<dyn crate::llm::LlmClient>) {
    let (ntx, _nrx) = tokio::sync::mpsc::channel(16);
    let runner = TaskRunner::with_llm(llm)
        .with_agent_name(AGENT)
        .with_channel_conversations(fx.tmp.path().to_path_buf(), None, 4)
        .with_retract_signer(fx.identity.clone(), 0);
    runner.register_client_notifier(task, ntx, true).await;
    if background {
        runner.set_turn_background(task, true).await.unwrap();
    }
    let spec = TaskSpec {
        channel: Some(ChannelContext {
            channel_id: fx.channel.clone(),
            channel_seq: fx.seq,
        }),
        ..user_turn("long job", task, None)
    };
    let _ = runner.run_sync(spec).await;
    runner.unregister_client_notifier(task).await;
}

fn agent_lines(fx: &Fixture) -> Vec<mur_common::channel::ChannelEvent> {
    ChannelService::open(fx.tmp.path())
        .unwrap()
        .load_events(&fx.channel)
        .unwrap()
        .into_iter()
        .filter(|e| matches!(e.actor, ChannelActor::Agent { .. }))
        .collect()
}

#[tokio::test]
async fn a_backgrounded_turn_writes_its_reply_to_the_channel() {
    let fx = fixture();
    let llm = Arc::new(crate::llm::stub::SequenceLlm::new(vec![end_turn_response(
        "all done",
    )]));
    run(&fx, "t-bg", true, llm).await;
    let lines = agent_lines(&fx);
    assert_eq!(lines.len(), 1, "{lines:?}");
    let ev = &lines[0];
    assert_eq!(ev.kind, EventKind::Message);
    assert_eq!(ev.payload["text"], "all done");
    assert_eq!(ev.payload["task_id"], "t-bg");
    assert_eq!(
        BackgroundEnd::from_payload(&ev.payload),
        Some(BackgroundEnd::Done)
    );
    assert!(ev.sig.is_some(), "signed as the agent");
}

#[tokio::test]
async fn a_foreground_turn_leaves_the_reply_to_the_client() {
    let fx = fixture();
    let llm = Arc::new(crate::llm::stub::SequenceLlm::new(vec![end_turn_response(
        "hi",
    )]));
    run(&fx, "t-fg", false, llm).await;
    assert!(agent_lines(&fx).is_empty());
}

struct Broken;

#[async_trait::async_trait]
impl crate::llm::LlmClient for Broken {
    async fn generate(
        &self,
        _: crate::llm::LlmRequest,
    ) -> Result<crate::llm::LlmResponse, crate::llm::LlmError> {
        Err(crate::llm::LlmError::Http("provider down".into()))
    }
    fn model_name(&self) -> &str {
        "broken"
    }
}

#[tokio::test]
async fn a_backgrounded_turn_that_fails_says_so_in_the_channel() {
    let fx = fixture();
    run(&fx, "t-fail", true, Arc::new(Broken)).await;
    let lines = agent_lines(&fx);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(
        BackgroundEnd::from_payload(&lines[0].payload),
        Some(BackgroundEnd::Failed)
    );
    let text = lines[0].payload["text"].as_str().unwrap();
    assert!(text.starts_with("turn ended:"), "{text}");
}

#[test]
fn the_reply_key_makes_a_retry_a_no_op() {
    let fx = fixture();
    let svc = ChannelService::open(fx.tmp.path()).unwrap();
    let id = &fx.identity;
    let key = mur_common::channel::background_reply_idempotency_key("t");
    let a = svc
        .append_signed(
            &fx.channel,
            id,
            0,
            ChannelActor::Agent { id: AGENT.into() },
            EventKind::Message,
            serde_json::json!({"text": "x"}),
            Some(key.clone()),
        )
        .unwrap();
    let b = svc
        .append_signed(
            &fx.channel,
            id,
            0,
            ChannelActor::Agent { id: AGENT.into() },
            EventKind::Message,
            serde_json::json!({"text": "x"}),
            Some(key),
        )
        .unwrap();
    assert_eq!(a.seq, b.seq);
}

/// `turn/background` promises the reply write only when the runtime can sign
/// it; murmur keeps the write otherwise, so a reply is never written by
/// nobody (#2712, version skew).
#[test]
fn the_runtime_only_promises_the_write_with_a_signer() {
    let fx = fixture();
    assert!(!TaskRunner::new_stub_echo().writes_background_replies());
    let unsigned = TaskRunner::new_stub_echo().with_channel_conversations(
        fx.tmp.path().to_path_buf(),
        None,
        4,
    );
    assert!(!unsigned.writes_background_replies());
    let signed = TaskRunner::new_stub_echo()
        .with_agent_name(AGENT)
        .with_channel_conversations(fx.tmp.path().to_path_buf(), None, 4)
        .with_retract_signer(fx.identity.clone(), 0);
    assert!(signed.writes_background_replies());
}
