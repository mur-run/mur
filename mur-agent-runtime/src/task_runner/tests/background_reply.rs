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
    assert_eq!(mur_common::channel::reply_to_seq(&ev.payload), Some(fx.seq));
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
    assert_eq!(
        mur_common::channel::reply_to_seq(&lines[0].payload),
        Some(fx.seq)
    );
}

/// #3196: a refused background turn still settles, but its `turn ended` line
/// must not go into the very log the refusal protects.
#[tokio::test]
async fn a_backgrounded_turn_naming_an_agent_log_writes_nothing() {
    use mur_common::agent::{HITL_CHANNEL_FILE, START_CHANNEL_FILE};
    for marker in [HITL_CHANNEL_FILE, START_CHANNEL_FILE] {
        let fx = fixture();
        std::fs::write(
            fx.tmp.path().join("agents").join(AGENT).join(marker),
            &fx.channel,
        )
        .unwrap();
        let llm = Arc::new(crate::llm::stub::SequenceLlm::new(vec![end_turn_response(
            "never sent",
        )]));
        run(&fx, "t-log", true, llm).await;
        let lines = agent_lines(&fx);
        assert!(lines.is_empty(), "{marker}: {lines:?}");
    }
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

/// #2748 review: a turn with no channel never reaches the reply write, so the
/// runtime must not promise it — the client keeps the write instead of both
/// sides leaving it to the other.
#[tokio::test]
async fn a_turn_without_a_channel_leaves_the_write_to_the_client() {
    let fx = fixture();
    let runner = TaskRunner::new_stub_echo()
        .with_agent_name(AGENT)
        .with_channel_conversations(fx.tmp.path().to_path_buf(), None, 4)
        .with_retract_signer(fx.identity.clone(), 0);
    assert!(runner.writes_background_replies());
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    runner
        .register_client_notifier("bare", tx.clone(), true)
        .await;
    assert!(!runner.set_turn_background("bare", true).await.unwrap());
    runner.parking().note_channel("in-channel");
    runner
        .register_client_notifier("in-channel", tx, true)
        .await;
    assert!(
        runner
            .set_turn_background("in-channel", true)
            .await
            .unwrap()
    );
}

/// The runtime's own failed and cancelled markers are the shared builders'
/// text, byte for byte: murmur writes the same under the same key.
#[test]
fn the_runtime_marker_is_the_shared_one() {
    use crate::turn_ledger::StopKind;
    let marker = |stop: StopKind| {
        mur_common::channel::turn_ended_marker(stop.as_str(), stop.remedy(AGENT).as_deref())
    };
    assert_eq!(
        marker(StopKind::Failed {
            error: "boom".into()
        }),
        mur_common::channel::failed_turn_marker("boom")
    );
    assert_eq!(
        marker(StopKind::Cancelled),
        mur_common::channel::cancelled_turn_marker()
    );
}

/// A channel whose write the store refuses (an unparseable manifest) gets
/// the reply spooled and raised as an open item instead of lost; once the
/// channel is back, a replay writes it under the same key and clears both.
#[test]
fn a_refused_channel_write_spools_the_reply_and_a_replay_saves_it() {
    use crate::task_runner::background_spool::{item_title, list};
    use crate::task_runner::turn_background::BackgroundReply;
    let fx = fixture();
    let manifest = fx
        .tmp
        .path()
        .join("channels")
        .join(&fx.channel)
        // `mur_channel::store`'s private MANIFEST_FILE.
        .join("channel.yaml");
    assert!(manifest.exists(), "fixture channel has its manifest here");
    let good = std::fs::read(&manifest).unwrap();
    std::fs::write(&manifest, "{ not: [yaml").unwrap();
    let runner = TaskRunner::new_stub_echo()
        .with_agent_name(AGENT)
        .with_channel_conversations(fx.tmp.path().to_path_buf(), None, 4)
        .with_retract_signer(fx.identity.clone(), 0);
    runner.write_background_reply(BackgroundReply {
        task_id: "t9",
        channel_id: &fx.channel,
        end: BackgroundEnd::Done,
        text: "all done",
        reply_to_seq: fx.seq,
        declined: false,
    });
    let spooled = list(fx.tmp.path(), AGENT);
    assert_eq!(spooled.len(), 1);
    assert_eq!(spooled[0].1.task_id, "t9");
    assert_eq!(spooled[0].1.event["text"], "all done");
    let title = item_title(&fx.channel, "t9");
    let open = |t: &str| {
        mur_open_items::open(fx.tmp.path())
            .iter()
            .any(|i| i.title == t)
    };
    assert!(open(&title), "the user is told, not only the audit log");
    assert_eq!(
        runner.replay_spooled_background_replies(),
        1,
        "still refused"
    );

    std::fs::write(&manifest, good).unwrap();
    assert_eq!(runner.replay_spooled_background_replies(), 0);
    assert!(list(fx.tmp.path(), AGENT).is_empty());
    assert!(!open(&title));
    let lines = agent_lines(&fx);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].payload["text"], "all done");
    assert_eq!(
        mur_common::channel::reply_to_seq(&lines[0].payload),
        Some(fx.seq)
    );
    assert_eq!(
        lines[0].idempotency_key.as_deref(),
        Some(mur_common::channel::background_reply_idempotency_key("t9").as_str())
    );
    assert_eq!(
        runner.replay_spooled_background_replies(),
        0,
        "nothing twice"
    );
    assert_eq!(agent_lines(&fx).len(), 1);
}

/// #2748 review: a backgrounded turn its channel gate refuses (here: it
/// names an event the channel does not have) never runs, but murmur has
/// already handed the write over, so the runtime still leaves its line.
#[tokio::test]
async fn a_backgrounded_turn_refused_before_it_ran_says_so_in_the_channel() {
    let mut fx = fixture();
    fx.seq += 99;
    let llm = Arc::new(crate::llm::stub::SequenceLlm::new(vec![]));
    run(&fx, "t-refused", true, llm).await;
    let lines = agent_lines(&fx);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(
        BackgroundEnd::from_payload(&lines[0].payload),
        Some(BackgroundEnd::Failed)
    );
    let text = lines[0].payload["text"].as_str().unwrap();
    assert!(text.starts_with("turn ended: failed"), "{text}");
}

/// Parks every call until `release` gets a permit; `entered` gains one per
/// call that reached the model.
struct Gated {
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

#[async_trait::async_trait]
impl crate::llm::LlmClient for Gated {
    async fn generate(
        &self,
        _: crate::llm::LlmRequest,
    ) -> Result<crate::llm::LlmResponse, crate::llm::LlmError> {
        self.entered.add_permits(1);
        self.release.acquire().await.expect("release").forget();
        Ok(end_turn_response("done"))
    }
    fn model_name(&self) -> &str {
        "gated"
    }
}

/// A turn moved to the background while it waited for its conversation, then
/// cancelled there: it never ran, but murmur has handed the write over, so
/// the runtime leaves exactly one line, in the shared cancelled text.
#[tokio::test]
async fn a_queued_backgrounded_turn_cancelled_says_so_once() {
    const WAIT: std::time::Duration = std::time::Duration::from_secs(5);
    let mut fx = fixture();
    let llm = Arc::new(Gated {
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    let runner = Arc::new(
        TaskRunner::with_llm(llm.clone())
            .with_agent_name(AGENT)
            .with_channel_conversations(fx.tmp.path().to_path_buf(), None, 4)
            .with_retract_signer(fx.identity.clone(), 0),
    );
    let start = |fx: &Fixture, text: &str, task: &str| {
        let spec = TaskSpec {
            channel: Some(ChannelContext {
                channel_id: fx.channel.clone(),
                channel_seq: fx.seq,
            }),
            ..user_turn(text, task, None)
        };
        let r = Arc::clone(&runner);
        tokio::spawn(async move { r.run_sync(spec).await })
    };

    let holder = start(&fx, "long job", "t-holder");
    tokio::time::timeout(WAIT, llm.entered.acquire())
        .await
        .expect("the first turn reached the model")
        .unwrap()
        .forget();

    fx.seq = ChannelService::open(fx.tmp.path())
        .unwrap()
        .append_message(
            &fx.channel,
            ChannelActor::local_human(),
            EventKind::Message,
            "second job",
            None,
        )
        .unwrap()
        .seq;
    let (ntx, _nrx) = tokio::sync::mpsc::channel(16);
    runner.parking().note_channel("t-queued");
    runner.register_client_notifier("t-queued", ntx, true).await;
    let queued = start(&fx, "second job", "t-queued");
    let locks = &runner.channel_conversations.as_ref().unwrap().locks;
    tokio::time::timeout(WAIT, async {
        while locks.waiting(&fx.channel) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the second turn waits for its conversation");

    assert!(
        runner.set_turn_background("t-queued", true).await.unwrap(),
        "the runtime takes over the reply"
    );
    runner.cancel("t-queued").await.expect("cancellable");
    let ended = tokio::time::timeout(WAIT, queued)
        .await
        .expect("it stops waiting for the running turn")
        .expect("join");
    assert!(matches!(ended, TaskOutcome::Cancelled(_)), "{ended:?}");
    runner.unregister_client_notifier("t-queued").await;

    llm.release.add_permits(1);
    let held = holder.await.expect("join");
    assert!(matches!(held, TaskOutcome::Completed(_)), "{held:?}");

    let lines = agent_lines(&fx);
    assert_eq!(lines.len(), 1, "{lines:?}");
    let ev = &lines[0];
    assert_eq!(ev.payload["task_id"], "t-queued");
    assert_eq!(mur_common::channel::reply_to_seq(&ev.payload), Some(fx.seq));
    assert_eq!(
        BackgroundEnd::from_payload(&ev.payload),
        Some(BackgroundEnd::Stopped)
    );
    assert_eq!(
        ev.payload["text"],
        mur_common::channel::cancelled_turn_marker()
    );
}

/// #3157: the runtime writes this reply, so it marks a declined one itself.
#[test]
fn a_declined_background_reply_is_marked() {
    use crate::task_runner::turn_background::BackgroundReply;
    for declined in [true, false] {
        let fx = fixture();
        TaskRunner::new_stub_echo()
            .with_agent_name(AGENT)
            .with_channel_conversations(fx.tmp.path().to_path_buf(), None, 4)
            .with_retract_signer(fx.identity.clone(), 0)
            .write_background_reply(BackgroundReply {
                task_id: "t1",
                channel_id: &fx.channel,
                end: BackgroundEnd::Done,
                text: "half",
                reply_to_seq: fx.seq,
                declined,
            });
        let lines = agent_lines(&fx);
        assert_eq!(lines.len(), 1);
        assert_eq!(
            mur_common::channel::is_declined_reply(&lines[0].payload),
            declined
        );
    }
}
