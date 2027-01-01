//! #3372: a history over its limit is cut well below it, so that the turns
//! until the next cut all start at the same message and share one cached
//! prefix. Cutting only what no longer fits moved the start on every turn.
use super::super::channel_conversation::ChannelConversationStore;
use super::super::conversation::{
    ConversationStore, estimated_tokens, trim_for_send, trim_room, within_limits,
};
use super::super::{HISTORY_CUT_DIVISOR, MAX_CONV_MESSAGES};
use crate::llm::RichMessage;

const TURNS: usize = 60;
/// Room for ten of [`turn`]'s turns.
const BUDGET: u64 = 1_000;
/// 60 turns, and a cut frees about five: ten cuts, with slack for rounding.
const MOST_CUTS: usize = 15;

fn text(role: &str, content: String) -> RichMessage {
    RichMessage::Text {
        role: role.into(),
        content,
    }
}

/// 400 characters, 100 estimated tokens.
fn turn(i: usize) -> [RichMessage; 2] {
    [
        text("user", format!("{i:0>200}")),
        text("agent", "a".repeat(200)),
    ]
}

fn first_text(history: &[RichMessage]) -> String {
    match &history[0] {
        RichMessage::Text { role, content } => {
            assert_eq!(role, "user", "a history opens on a user message");
            content.clone()
        }
        other => panic!("expected text, got {other:?}"),
    }
}

/// How often the first message differs from the turn before.
fn moves(firsts: &[String]) -> usize {
    firsts.windows(2).filter(|w| w[0] != w[1]).count()
}

#[test]
fn a_send_starts_where_the_last_one_did_until_the_next_cut() {
    let pinned_len = 800;
    let room = trim_room(BUDGET, pinned_len);
    let mut stored = Vec::new();
    let mut firsts = Vec::new();
    for i in 0..TURNS {
        stored.extend(turn(i));
        let sent = trim_for_send(stored.clone(), BUDGET, pinned_len);
        assert!(estimated_tokens(&sent) <= room, "turn {i} is over its room");
        firsts.push(first_text(&sent));
    }
    let n = moves(&firsts);
    assert!((1..=MOST_CUTS).contains(&n), "{n} cuts in {TURNS} turns");
}

#[test]
fn the_task_store_cuts_once_in_many_turns() {
    let mut store = ConversationStore {
        budget_tokens: BUDGET,
        ..Default::default()
    };
    let mut firsts = Vec::new();
    for i in 0..TURNS {
        let mut h = store.prior(Some("c"));
        h.extend(turn(i));
        store.remember("c".into(), h);
        let kept = store.prior(Some("c"));
        assert!(within_limits(&kept, BUDGET, 1), "turn {i} is over budget");
        firsts.push(first_text(&kept));
    }
    let n = moves(&firsts);
    assert!((1..=MOST_CUTS).contains(&n), "{n} cuts in {TURNS} turns");
}

#[test]
fn the_channel_store_cuts_once_in_many_turns() {
    let mut store = ChannelConversationStore::new(None, BUDGET);
    let mut firsts = Vec::new();
    for i in 0..TURNS {
        let ledger = RichMessage::TurnLedger {
            turn: 1,
            memory: crate::turn_ledger::TurnMemory::empty(0),
        };
        store.remember_turn("ch", i as u64, &format!("{i:0>400}"), "ok", ledger);
        let visible: Vec<_> = store.map["ch"]
            .entries
            .iter()
            .filter(|e| e.seq.is_some())
            .map(|e| e.message.clone())
            .collect();
        firsts.push(first_text(&visible));
    }
    let n = moves(&firsts);
    assert!((1..=MOST_CUTS).contains(&n), "{n} cuts in {TURNS} turns");
}

#[test]
fn the_message_ceiling_is_cut_to_the_same_share() {
    let mut store = ConversationStore {
        budget_tokens: u64::MAX,
        ..Default::default()
    };
    let small = |n: usize| -> Vec<_> {
        (0..n)
            .flat_map(|i| [text("user", i.to_string()), text("agent", "ok".into())])
            .collect()
    };
    store.remember("at".into(), small(MAX_CONV_MESSAGES / 2));
    assert_eq!(store.prior(Some("at")).len(), MAX_CONV_MESSAGES);
    store.remember("over".into(), small(MAX_CONV_MESSAGES / 2 + 1));
    assert_eq!(
        store.prior(Some("over")).len(),
        MAX_CONV_MESSAGES / HISTORY_CUT_DIVISOR as usize
    );
}

/// A turn larger than the whole room is kept while it is the newest, and goes
/// whole on the next turn.
#[test]
fn an_oversized_turn_is_kept_only_while_it_is_the_newest() {
    let big = [text("user", "b".repeat(8_000)), text("agent", "ok".into())];
    let mut stored: Vec<_> = turn(0).into_iter().chain(big).collect();
    let sent = trim_for_send(stored.clone(), BUDGET, 0);
    assert_eq!(sent.len(), 2);
    assert_eq!(first_text(&sent), "b".repeat(8_000));
    stored.extend(turn(2));
    let sent = trim_for_send(stored, BUDGET, 0);
    assert_eq!(sent.len(), 2);
    assert_eq!(first_text(&sent), format!("{:0>200}", 2));
}

#[test]
fn a_history_that_does_not_open_on_a_user_message_is_cut_by_turn() {
    let mut odd = vec![text("agent", "x".repeat(8_000))];
    assert_eq!(trim_for_send(odd.clone(), BUDGET, 0).len(), 1);
    assert!(trim_for_send(Vec::new(), BUDGET, 0).is_empty());
    odd.extend(turn(1));
    odd.extend(turn(2));
    let sent = trim_for_send(odd, BUDGET, 0);
    assert_eq!(sent.len(), 4, "only the headless opening goes");
    assert_eq!(first_text(&sent), format!("{:0>200}", 1));
}

/// Answers anything, keeps what it was sent, and can take `budget` of history.
struct Sized {
    budget: Option<u64>,
    seen: std::sync::Mutex<Vec<crate::llm::LlmRequest>>,
}

#[async_trait::async_trait]
impl crate::llm::LlmClient for Sized {
    async fn generate(
        &self,
        req: crate::llm::LlmRequest,
    ) -> Result<crate::llm::LlmResponse, crate::llm::LlmError> {
        self.seen.lock().unwrap().push(req);
        Ok(crate::llm::LlmResponse {
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            text: "ok".into(),
            input_tokens: 0,
            output_tokens: 0,
            model: "sized".into(),
            tool_calls: vec![],
            stop_reason: crate::llm::StopReason::EndTurn,
            registry_key: None,
        })
    }
    fn model_name(&self) -> &str {
        "sized"
    }
    fn history_budget(&self) -> Option<u64> {
        self.budget
    }
}

/// Estimated tokens one real turn sends, with 60 turns (6,000 tokens) stored
/// under a store budget of 10,000.
async fn sent_with(budget: Option<u64>, agentic: bool) -> u64 {
    let llm = std::sync::Arc::new(Sized {
        budget,
        seen: Default::default(),
    });
    let dir = tempfile::tempdir().unwrap();
    let mut runner = super::super::TaskRunner::with_llm(llm.clone())
        .with_conversation_memory(dir.path().to_path_buf(), Some(10_000));
    if agentic {
        runner = runner
            .with_pending_approvals(super::empty_pending_approvals())
            .with_notifier(tokio::sync::mpsc::channel(16).0);
    }
    let history = (0..TURNS).flat_map(turn).collect();
    runner
        .conversations
        .lock()
        .unwrap()
        .remember("c".into(), history);
    let spec = super::super::TaskSpec {
        context_task_id: Some("c".into()),
        ..super::loop_spec("go")
    };
    std::sync::Arc::new(runner).run_sync(spec).await;
    let seen = llm.seen.lock().unwrap();
    let history: Vec<_> = seen[0]
        .messages
        .iter()
        .filter(|m| matches!(m, RichMessage::Text { role, .. } if role != "system"))
        .cloned()
        .collect();
    estimated_tokens(&history)
}

#[tokio::test]
async fn a_model_with_less_room_than_the_store_is_sent_less() {
    for agentic in [false, true] {
        assert!(sent_with(None, agentic).await >= 6_000);
        assert!(sent_with(Some(20_000), agentic).await >= 6_000);
        let small = sent_with(Some(BUDGET), agentic).await;
        assert!((1..=BUDGET).contains(&small), "{small} tokens were sent");
    }
}
