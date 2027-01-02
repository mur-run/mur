//! Every turn of one conversation hands the model client the same
//! `conversation_id`, although `context.task_id` changes each turn.

use super::*;
use crate::llm::{LlmClient, LlmError, LlmRequest, LlmResponse};
use crate::protocol::methods::message_send::ChannelContext;

#[derive(Default)]
struct Recording(Mutex<Vec<String>>);

#[async_trait::async_trait]
impl LlmClient for Recording {
    async fn generate(&self, req: LlmRequest) -> Result<LlmResponse, LlmError> {
        let id = req.conversation_id.expect("a turn names its conversation");
        self.0.lock().unwrap().push(id);
        Ok(end_turn_response("ok"))
    }
    fn model_name(&self) -> &str {
        "recording"
    }
}

/// Run `turns` in order on one runner and return the id each one sent.
/// `looped` picks the agentic loop over the tools-free step.
async fn ids(agent: &str, looped: bool, turns: Vec<TaskSpec>) -> Vec<String> {
    let llm = Arc::new(Recording::default());
    let mut runner = TaskRunner::with_llm(llm.clone()).with_agent_name(agent);
    if looped {
        runner = runner.with_pending_approvals(Arc::new(tokio::sync::Mutex::new(HashMap::new())));
    }
    for t in turns {
        let _ = runner.run_sync(t).await;
    }
    llm.0.lock().unwrap().clone()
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
    assert_eq!(got[0], got[1]);
}

#[test]
fn a_channel_is_one_conversation_per_agent_and_its_name_stays_here() {
    let id = |agent: &str, turn: &str, parent: Option<&str>, channel: &str| {
        let r = TaskRunner::new_stub_echo().with_agent_name(agent);
        r.begin_conversation_turn(turn, &in_channel(user_turn("x", turn, parent), channel, 1));
        r.conversation_id(turn)
    };
    let first = id("a", "t1", None, "fleet-secret");
    assert_eq!(first, id("a", "t2", Some("someone-elses"), "fleet-secret"));
    assert_ne!(first, id("b", "t1", None, "fleet-secret"));
    assert_ne!(first, id("a", "t1", None, "fleet-other"));
    assert!(uuid::Uuid::parse_str(&first).is_ok(), "{first}");
}
