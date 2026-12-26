//! #3157: a declined request must not be sent again on later turns, or the
//! model declines those too. The turns before it, and the record of tools it
//! ran, stay.
use super::*;
use crate::llm::RichMessage;
use crate::protocol::methods::message_send::ChannelContext;
use mur_channel::ChannelService;
use mur_common::channel::{ChannelActor, EventKind};
use mur_common::identity::AgentIdentity;

const DECLINED: &str = "zebra-request";
const AGENT: &str = "smith";
/// Shown before the refusal when a tool runs first and the turn streams.
const PARTIAL: &str = "half-an-answer";

/// Declines any request that still carries [`DECLINED`], as the provider does
/// while the declined turn is in the history. `tool_first` calls a tool once
/// before declining. Records every request.
struct Decliner {
    seen: std::sync::Mutex<Vec<Vec<RichMessage>>>,
    tool_first: std::sync::atomic::AtomicBool,
    /// The refused call's error, so another failure can be the control.
    fail: fn() -> crate::llm::LlmError,
}

#[async_trait::async_trait]
impl crate::llm::LlmClient for Decliner {
    async fn generate(
        &self,
        req: crate::llm::LlmRequest,
    ) -> Result<crate::llm::LlmResponse, crate::llm::LlmError> {
        let declined = format!("{:?}", req.messages).contains(DECLINED);
        self.seen.lock().unwrap().push(req.messages);
        if !declined {
            return Ok(end_turn_response("fine"));
        }
        if self.tool_first.swap(false, Ordering::SeqCst) {
            let mut call = tool_call_response("c1", "ls");
            call.text = PARTIAL.into();
            return Ok(call);
        }
        Err((self.fail)())
    }
    fn model_name(&self) -> &str {
        "decliner"
    }
}

fn decliner(tool_first: bool) -> Arc<Decliner> {
    Arc::new(Decliner {
        seen: Default::default(),
        tool_first: tool_first.into(),
        fail: || crate::llm::LlmError::SafetyPolicyRejected("declined".into()),
    })
}

impl Decliner {
    fn last_request(&self) -> String {
        format!("{:?}", self.seen.lock().unwrap().last().expect("a request"))
    }
}

fn runner(llm: Arc<Decliner>) -> TaskRunner {
    TaskRunner::with_llm(llm)
        .with_agent_name(AGENT)
        .with_tools(vec![Arc::new(CountingBashTool::default())])
        .with_tools_policy(vec![mur_common::agent::ToolRule {
            pattern: "bash".into(),
            policy: mur_common::agent::ToolPolicy::Allow,
            risk: None,
            bypass_builtin_tier_floor: Default::default(),
        }])
        .with_pending_approvals(empty_pending_approvals())
        .with_notifier(tokio::sync::mpsc::channel(64).0)
        .with_hitl_timeout_secs(1)
        .with_iteration_ceiling(5)
}

fn assert_recovered(llm: &Decliner, outcome: &TaskOutcome, ran_tool: bool) {
    let sent = llm.last_request();
    assert!(!sent.contains(DECLINED), "declined text sent again: {sent}");
    assert!(
        !sent.contains(PARTIAL),
        "refused partial reply sent: {sent}"
    );
    assert!(sent.contains("first question"), "earlier turn lost: {sent}");
    assert_eq!(sent.contains("\"bash\""), ran_tool, "tool record: {sent}");
    assert!(matches!(outcome, TaskOutcome::Completed(_)), "{outcome:?}");
}

#[tokio::test]
async fn a_task_id_conversation_recovers_after_a_refusal() {
    for tool in [false, true] {
        let llm = decliner(tool);
        let r = Arc::new(runner(llm.clone()));
        r.clone()
            .run_sync(user_turn("first question", "t1", None))
            .await;
        let refused = r
            .clone()
            .run_sync(user_turn(DECLINED, "t2", Some("t1")))
            .await;
        let TaskOutcome::Failed(task) = refused else {
            panic!("must be refused: {refused:?}");
        };
        // The client threads onto the ended turn only when told it is stored.
        let remembered = task
            .usage
            .as_ref()
            .is_some_and(|u| u[REMEMBERED_KEY] == true);
        let ctx = if remembered { "t2" } else { "t1" };
        let next = r
            .run_sync(user_turn("next question", "t3", Some(ctx)))
            .await;
        assert_recovered(&llm, &next, tool);
    }
}

/// `cold` drops the cache before the next turn, so the history is rebuilt
/// from the channel log, which still holds the declined message.
async fn channel_recovers(tool: bool, cold: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let me = Arc::new(AgentIdentity::generate());
    me.save(&tmp.path().join("agents").join(AGENT)).unwrap();
    let svc = ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_agent(AGENT, mur_channel::service::ChannelOwner::Legacy)
        .unwrap()
        .id;
    let llm = decliner(tool);
    let build = || {
        Arc::new(
            runner(llm.clone())
                .with_channel_conversations(tmp.path().to_path_buf(), None, 4)
                .with_retract_signer(me.clone(), 1),
        )
    };
    let human = |text: &str| {
        svc.append_message(
            &ch,
            ChannelActor::local_human(),
            EventKind::Message,
            text,
            None,
        )
        .unwrap()
        .seq
    };
    let reply = |text: &str, seq: u64| {
        svc.append_signed(
            &ch,
            &me,
            1,
            ChannelActor::Agent { id: AGENT.into() },
            EventKind::Message,
            serde_json::json!({ "text": text, "reply_to_seq": seq }),
            None,
        )
        .unwrap();
    };
    let spec = |text: &str, id: &str, seq: u64| TaskSpec {
        channel: Some(ChannelContext {
            channel_id: ch.clone(),
            channel_seq: seq,
        }),
        ..user_turn(text, id, None)
    };
    let r = build();
    let s = human("first question");
    r.clone().run_sync(spec("first question", "t1", s)).await;
    reply("fine", s);
    let s = human(DECLINED);
    let refused = r.clone().run_sync(spec(DECLINED, "t2", s)).await;
    let TaskOutcome::Failed(task) = refused else {
        panic!("must be refused: {refused:?}");
    };
    let error = task.error.expect("error").message;
    reply(&format!("turn ended: {error}"), s);
    let r = if cold { build() } else { r };
    let s = human("next question");
    let next = r.run_sync(spec("next question", "t3", s)).await;
    // A cache rebuilt from the log has no ledgers, for any kind of turn.
    assert_recovered(&llm, &next, tool && !cold);
}

#[tokio::test]
async fn a_channel_conversation_recovers_after_a_refusal() {
    channel_recovers(false, false).await;
    channel_recovers(true, false).await;
}

#[tokio::test]
async fn a_channel_rebuilt_from_its_log_leaves_the_declined_request_out() {
    channel_recovers(false, true).await;
}

/// Text was shown before the refusal, so the turn completes instead of
/// failing; its request is left out all the same, on both histories.
#[tokio::test]
async fn a_refusal_after_shown_text_is_left_out_too() {
    let llm = decliner(true);
    let r = runner(llm.clone());
    let stream = |spec| {
        let (sink, _) = tokio::sync::mpsc::channel(64);
        r.run_sync_streaming(spec, sink, None)
    };
    stream(user_turn("first question", "t1", None)).await;
    let refused = stream(user_turn(DECLINED, "t2", Some("t1"))).await;
    let TaskOutcome::Completed(task) = &refused else {
        panic!("shown text settles the turn: {refused:?}");
    };
    let reply = text_of(task.messages.last().expect("reply"));
    assert!(reply.contains(PARTIAL), "the user keeps it: {reply}");
    let usage = task.usage.as_ref().expect("usage");
    assert!(mur_common::channel::is_marked_declined(usage), "{usage}");
    let next = stream(user_turn("next question", "t3", Some("t2"))).await;
    assert_recovered(&llm, &next, true);
}

/// Control (#2071): any other failure is remembered with its request.
#[tokio::test]
async fn another_failure_keeps_its_request() {
    let llm = Arc::new(Decliner {
        seen: Default::default(),
        tool_first: false.into(),
        fail: || crate::llm::LlmError::PermissionDenied(403, "boom".into()),
    });
    let r = Arc::new(runner(llm.clone()));
    r.clone().run_sync(user_turn(DECLINED, "t1", None)).await;
    r.run_sync(user_turn("next", "t2", Some("t1"))).await;
    assert!(llm.last_request().contains(DECLINED));
}

/// A cache written before the fix still holds the words; the log's projection
/// corrects it, so a conversation that is already stuck recovers.
#[test]
fn a_cache_that_kept_the_declined_words_is_corrected() {
    use crate::task_runner::channel_conversation::ChannelConversationStore;
    use mur_channel::conversation::{Assessment, ProjectedMessage, Role};
    use mur_common::channel::{DECLINED_REPLY_PLACEHOLDER, DECLINED_REQUEST_PLACEHOLDER};
    let assessment = |request: &str, reply: &str, last| Assessment {
        projected: [(0, Role::User, request), (1, Role::Agent, reply)]
            .map(|(seq, role, text)| ProjectedMessage {
                seq,
                role,
                text: text.into(),
                untrusted: false,
                reply_to_seq: None,
            })
            .into(),
        log_last_seq: last,
        rebuilt_after_repair: None,
        anchor_dirty: false,
        retracted: vec![],
        ignored_retracts: vec![],
        turn_originator: mur_channel::conversation::originator::Originator::Human { key: None },
    };
    let mut store = ChannelConversationStore::default();
    let stuck = store.reconcile("ch", &assessment(DECLINED, "turn ended: x", 2), 2);
    assert!(format!("{stuck:?}").contains(DECLINED), "precondition");
    let fixed = assessment(DECLINED_REQUEST_PLACEHOLDER, DECLINED_REPLY_PLACEHOLDER, 4);
    let sent = format!("{:?}", store.reconcile("ch", &fixed, 4));
    assert!(!sent.contains(DECLINED), "{sent}");
    assert!(sent.contains(DECLINED_REQUEST_PLACEHOLDER), "{sent}");
}
