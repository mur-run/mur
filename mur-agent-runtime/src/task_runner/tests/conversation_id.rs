//! Every turn of one conversation hands the model client the same
//! `conversation_id`, although `context.task_id` changes each turn.

use super::*;
use crate::llm::{LlmClient, LlmError, LlmRequest, LlmResponse};
use crate::protocol::methods::message_send::ChannelContext;
use mur_channel::ChannelService;
use mur_common::channel::{ChannelActor, EventKind};
use tokio::sync::Notify;

/// Input of the turn whose first model call waits for [`Recording::resume`].
const HELD: &str = "held";

#[derive(Default)]
struct Recording {
    ids: Mutex<Vec<String>>,
    /// Ids the held turn sent, apart from the turns that overtake it.
    held: Mutex<Vec<String>>,
    reached: Notify,
    resume: Notify,
}

#[async_trait::async_trait]
impl LlmClient for Recording {
    async fn generate(&self, req: LlmRequest) -> Result<LlmResponse, LlmError> {
        let id = req.conversation_id.expect("a turn names its conversation");
        let is_held = req.messages.iter().any(
            |m| matches!(m, crate::llm::RichMessage::Text { content, .. } if content.contains(HELD)),
        );
        if !is_held {
            self.ids.lock().unwrap().push(id);
            return Ok(end_turn_response("ok"));
        }
        let call = {
            let mut held = self.held.lock().unwrap();
            held.push(id);
            held.len()
        };
        if call > 1 {
            return Ok(end_turn_response("ok"));
        }
        self.reached.notify_one();
        self.resume.notified().await;
        Ok(tool_call_response("c1", "true"))
    }
    fn model_name(&self) -> &str {
        "recording"
    }
}

fn runner(agent: &str, looped: bool) -> (Arc<Recording>, TaskRunner) {
    let llm = Arc::new(Recording::default());
    let runner = TaskRunner::with_llm(llm.clone()).with_agent_name(agent);
    if looped {
        return (
            llm,
            runner.with_pending_approvals(empty_pending_approvals()),
        );
    }
    (llm, runner)
}

async fn complete(runner: &TaskRunner, turn: TaskSpec) {
    let out = runner.run_sync(turn).await;
    assert!(matches!(out, TaskOutcome::Completed(_)), "{out:?}");
}

/// Run `turns` in order on one runner and return the id each one sent.
/// `looped` picks the agentic loop over the tools-free step.
async fn ids(agent: &str, looped: bool, turns: Vec<TaskSpec>) -> Vec<String> {
    let (llm, runner) = runner(agent, looped);
    for t in turns {
        complete(&runner, t).await;
    }
    llm.ids.lock().unwrap().clone()
}

fn in_channel(mut spec: TaskSpec, channel: &str, seq: u64) -> TaskSpec {
    spec.channel = Some(ChannelContext {
        channel_id: channel.into(),
        channel_seq: seq,
    });
    spec
}

#[tokio::test]
async fn a_conversation_keeps_one_id_and_another_gets_its_own() {
    for looped in [false, true] {
        let got = ids(
            "a",
            looped,
            vec![
                user_turn("1", "t1", None),
                user_turn("2", "t2", Some("t1")),
                user_turn("3", "t3", Some("t2")),
                user_turn("other", "u1", None),
            ],
        )
        .await;
        assert_eq!(got.len(), 4, "{got:?}");
        assert_eq!(got[0], got[1], "looped={looped}");
        assert_eq!(got[1], got[2], "looped={looped}");
        assert_ne!(got[0], got[3], "looped={looped}");
    }
}

/// After a restart the parent is unknown: the id may change once, then holds.
#[tokio::test]
async fn an_unknown_parent_starts_an_id_that_then_holds() {
    let turns = vec![
        user_turn("1", "t8", Some("lost")),
        user_turn("2", "t9", Some("t8")),
    ];
    let got = ids("a", true, turns).await;
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0], got[1]);
}

/// A turn keeps its id even when so many others start meanwhile that its
/// record is evicted.
#[tokio::test]
async fn a_turn_keeps_its_id_while_others_push_its_record_out() {
    let (llm, runner) = runner("a", true);
    complete(&runner, user_turn("1", "t1", None)).await;
    let overtake = async {
        llm.reached.notified().await;
        for i in 0..=super::super::MAX_REGISTRY_ENTRIES {
            complete(&runner, user_turn("x", &format!("other-{i}"), None)).await;
        }
        llm.resume.notify_one();
    };
    tokio::join!(
        complete(&runner, user_turn(HELD, "t2", Some("t1"))),
        overtake
    );
    let held = llm.held.lock().unwrap().clone();
    assert_eq!(held.len(), 2, "{held:?}");
    assert_eq!(held[0], llm.ids.lock().unwrap()[0], "continues t1");
    assert_eq!(held[0], held[1], "the same id on both calls of the turn");
}

/// A channel turn that is refused ran nothing, so it changes nothing.
#[tokio::test]
async fn a_refused_channel_turn_leaves_the_conversation_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let (llm, runner) = runner("a", true);
    let runner = runner.with_channel_conversations(tmp.path().to_path_buf(), None, 4);
    complete(&runner, user_turn("1", "t1", None)).await;
    complete(&runner, user_turn("2", "t2", Some("t1"))).await;
    let refused = in_channel(user_turn("x", "t2", None), "no-such-channel", 1);
    let out = runner.run_sync(refused).await;
    assert!(matches!(out, TaskOutcome::Failed(_)), "{out:?}");
    complete(&runner, user_turn("3", "t3", Some("t2"))).await;
    let got = llm.ids.lock().unwrap().clone();
    assert_eq!(got.len(), 3, "{got:?}");
    assert_eq!(got[0], got[2]);
}

#[tokio::test]
async fn a_channel_is_one_conversation_and_no_task_id_can_name_it() {
    let tmp = tempfile::tempdir().unwrap();
    mur_common::identity::AgentIdentity::generate()
        .save(&tmp.path().join("agents").join("a"))
        .unwrap();
    let svc = ChannelService::open(tmp.path()).unwrap();
    let channel = || {
        svc.create_for_agent("a", mur_channel::service::ChannelOwner::Legacy)
            .unwrap()
            .id
    };
    let (ch, other) = (channel(), channel());
    let (llm, runner) = runner("a", true);
    let runner = runner.with_channel_conversations(tmp.path().to_path_buf(), None, 4);
    for (turn, parent, c) in [
        ("t1", None, &ch),
        ("t2", Some("someone-elses"), &ch),
        ("t3", None, &other),
    ] {
        let human = ChannelActor::local_human();
        let said = svc
            .append_message(c, human, EventKind::Message, "hi", None)
            .unwrap();
        complete(
            &runner,
            in_channel(user_turn("hi", turn, parent), c, said.seq),
        )
        .await;
    }
    complete(&runner, user_turn("x", &format!("channel:{ch}"), None)).await;
    let got = llm.ids.lock().unwrap().clone();
    assert_eq!(got.len(), 4, "{got:?}");
    assert_eq!(got[0], got[1], "one channel, one conversation");
    assert_ne!(got[0], got[2], "another channel");
    assert_ne!(got[0], got[3], "a task id spelled like the channel");
}

/// Agents do not share a prompt, and the id names nobody: it leaves the
/// machine.
#[tokio::test]
async fn an_id_is_per_agent_and_opaque() {
    let a = ids("a", true, vec![user_turn("x", "t1", None)]).await;
    let b = ids("b", true, vec![user_turn("x", "t1", None)]).await;
    assert_ne!(a, b);
    assert!(uuid::Uuid::parse_str(&a[0]).is_ok(), "{a:?}");
}
