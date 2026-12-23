//! Yield spec §5.1–§5.2: a reply finds its own turn's ledger by
//! `reply_to_seq`, and a turn whose reply is not logged yet waits for it.
use crate::llm::RichMessage;
use crate::task_runner::channel_conversation::ChannelConversationStore;
use crate::turn_memory::{ToolMemory, ToolMemoryStatus, TurnMemory};
use mur_channel::conversation::{Assessment, ProjectedMessage, Role};

const CH: &str = "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";

fn user(seq: u64, text: &str) -> ProjectedMessage {
    ProjectedMessage {
        seq,
        role: Role::User,
        text: text.into(),
        untrusted: false,
        reply_to_seq: None,
    }
}

fn reply(seq: u64, to: Option<u64>, text: &str) -> ProjectedMessage {
    ProjectedMessage {
        role: Role::Agent,
        reply_to_seq: to,
        ..user(seq, text)
    }
}

fn log(projected: Vec<ProjectedMessage>, last: u64) -> Assessment {
    Assessment {
        projected,
        log_last_seq: last,
        rebuilt_after_repair: None,
        anchor_dirty: false,
        retracted: vec![],
        ignored_retracts: vec![],
        turn_originator: mur_channel::conversation::originator::Originator::Human { key: None },
    }
}

/// A ledger recognisable by the one tool it ran.
fn ledger(tool: &str) -> RichMessage {
    let mut memory = TurnMemory::empty(0);
    memory.tools = vec![ToolMemory {
        tool: tool.into(),
        target: "x".into(),
        status: ToolMemoryStatus::Ok,
        error: None,
        excerpt: None,
    }];
    memory.narrative_only = false;
    RichMessage::TurnLedger { turn: 1, memory }
}

fn shape(h: &[RichMessage]) -> Vec<String> {
    h.iter()
        .map(|m| match m {
            RichMessage::Text { role, content } => format!("{role}:{content}"),
            RichMessage::TurnLedger { memory, .. } => format!("ledger:{}", memory.tools[0].tool),
            other => panic!("unexpected message {other:?}"),
        })
        .collect()
}

/// A asks at 0, B at 1. B's reply is logged first (2), then A's (3),
/// whichever turn ended first.
#[test]
fn replies_out_of_order_keep_their_own_ledgers() {
    for a_ends_first in [false, true] {
        let mut store = ChannelConversationStore::default();
        store.reconcile(CH, &log(vec![], 0), 0);
        store.reconcile(CH, &log(vec![user(0, "A")], 1), 1);
        let mut ends = [(1, "B", "b"), (0, "A", "a")];
        if a_ends_first {
            ends.reverse();
        }
        for (seq, asked, tool) in ends {
            store.remember_turn(CH, seq, asked, "same text", ledger(tool));
        }
        let all = vec![
            user(0, "A"),
            user(1, "B"),
            reply(2, Some(1), "same text"),
            reply(3, Some(0), "same text"),
        ];
        let h = store.reconcile(CH, &log(all, 4), 4);
        assert_eq!(
            shape(&h),
            vec![
                "user:A",
                "user:B",
                "agent:same text",
                "ledger:b",
                "agent:same text",
                "ledger:a"
            ],
            "a_ends_first: {a_ends_first}"
        );
    }
}

/// C is admitted between A's `remember_turn` and A's log append.
#[test]
fn a_turn_waits_hidden_until_its_reply_is_logged() {
    let mut store = ChannelConversationStore::default();
    store.reconcile(CH, &log(vec![], 0), 0);
    store.remember_turn(CH, 0, "A", "done", ledger("a"));
    let h = store.reconcile(CH, &log(vec![user(0, "A")], 1), 1);
    assert_eq!(shape(&h), vec!["user:A"], "not sent before it is logged");
    store.remember_turn(CH, 1, "C", "ok", ledger("c"));
    let all = vec![
        user(0, "A"),
        user(1, "C"),
        reply(2, Some(0), "done"),
        reply(3, Some(1), "ok"),
    ];
    let h = store.reconcile(CH, &log(all, 4), 4);
    assert_eq!(
        shape(&h),
        vec![
            "user:A",
            "user:C",
            "agent:done",
            "ledger:a",
            "agent:ok",
            "ledger:c"
        ]
    );
}

/// A failed foreground turn: murmur's marker is not the runtime's text.
#[test]
fn a_keyed_reply_with_other_text_keeps_the_ledger_and_the_logs_text() {
    let mut store = ChannelConversationStore::default();
    store.reconcile(CH, &log(vec![], 0), 0);
    store.remember_turn(CH, 0, "A", "turn ended: failed — boom", ledger("a"));
    let all = vec![user(0, "A"), reply(1, Some(0), "turn ended: boom")];
    let h = store.reconcile(CH, &log(all, 2), 2);
    assert_eq!(
        shape(&h),
        vec!["user:A", "agent:turn ended: boom", "ledger:a"]
    );
}

/// Without the key only the newest turn is a candidate, and only on equal
/// text: a guess must not put a ledger on the wrong turn.
#[test]
fn an_unkeyed_reply_never_takes_an_older_turns_ledger() {
    let mut store = ChannelConversationStore::default();
    store.reconcile(CH, &log(vec![], 0), 0);
    store.remember_turn(CH, 0, "A", "ok", ledger("a"));
    store.reconcile(CH, &log(vec![user(0, "A")], 1), 1);
    store.remember_turn(CH, 1, "B", "runtime text", ledger("b"));
    let all = vec![user(0, "A"), user(1, "B"), reply(2, None, "ok")];
    let h = store.reconcile(CH, &log(all, 3), 3);
    assert_eq!(shape(&h), vec!["user:A", "user:B", "agent:ok"]);
}

/// A cache file from before `turn_seq`: the entries belong to the user
/// message they follow.
#[test]
fn a_cache_file_without_turn_seq_still_confirms() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = ChannelConversationStore::new(Some(dir.path()), 8_000);
    store.reconcile(CH, &log(vec![], 0), 0);
    store.remember_turn(CH, 0, "A", "done", ledger("a"));
    let path = dir.path().join("channels").join(format!("{CH}.json"));
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for e in v["entries"].as_array_mut().unwrap() {
        e.as_object_mut().unwrap().remove("turn_seq");
    }
    std::fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();

    let mut after = ChannelConversationStore::new(Some(dir.path()), 8_000);
    let all = vec![user(0, "A"), reply(1, None, "done")];
    let h = after.reconcile(CH, &log(all, 2), 2);
    assert_eq!(shape(&h), vec!["user:A", "agent:done", "ledger:a"]);
}

/// `mur agent send '@agent'` never logs its replies. Their hidden entries
/// must not push out a turn the model can see.
#[test]
fn replies_that_never_arrive_do_not_use_the_history_budget() {
    const SENDS: u64 = 5;
    // A 300-char reply and its ledger are about 110 tokens: one such pair fits
    // beside the visible turns, two do not.
    let mut store = ChannelConversationStore::new(None, 160);
    store.reconcile(CH, &log(vec![], 0), 0);
    store.remember_turn(CH, 0, "A", "done", ledger("a"));
    let mut all = vec![user(0, "A"), reply(1, Some(0), "done")];
    for seq in 2..2 + SENDS {
        store.reconcile(CH, &log(all.clone(), seq), seq);
        store.remember_turn(CH, seq, "send", &"x".repeat(300), ledger("s"));
        all.push(user(seq, "send"));
    }
    let next = 2 + SENDS;
    let h = store.reconcile(CH, &log(all, next), next);
    let mut want = vec!["user:A", "agent:done", "ledger:a"];
    want.extend(["user:send"; SENDS as usize]);
    assert_eq!(shape(&h), want);

    // Older hidden entries have a bound of their own: only the newest such
    // turn is kept, beside the one that just ended.
    let waiting: Vec<_> = store.map[CH]
        .entries
        .iter()
        .filter(|e| e.seq.is_none())
        .map(|e| e.turn_seq)
        .collect();
    let kept = [next - 2, next - 2, next - 1, next - 1].map(Some);
    assert_eq!(waiting, kept);
}

/// A trimmed turn takes its hidden entries with it.
#[test]
fn a_trimmed_turn_leaves_no_hidden_entries() {
    let mut store = ChannelConversationStore::new(None, 100);
    store.reconcile(CH, &log(vec![], 0), 0);
    store.remember_turn(CH, 0, &"q".repeat(300), "ok", ledger("a"));
    store.remember_turn(CH, 1, &"r".repeat(300), "ok", ledger("b"));
    let left: Vec<_> = store.map[CH]
        .entries
        .iter()
        .map(|e| e.seq.or(e.turn_seq))
        .collect();
    assert_eq!(left, vec![Some(1); 3]);
}

/// A withdrawn message takes its own waiting reply, not its neighbour's.
#[test]
fn a_retract_drops_only_its_own_hidden_entries() {
    let mut store = ChannelConversationStore::default();
    store.reconcile(CH, &log(vec![], 0), 0);
    let mut toolless = ledger("a");
    if let RichMessage::TurnLedger { memory, .. } = &mut toolless {
        memory.tools.clear();
    }
    store.remember_turn(CH, 0, "A", "same", toolless);
    store.remember_turn(CH, 1, "B", "same", ledger("b"));
    let mut a = log(vec![user(1, "B"), reply(3, Some(1), "same")], 4);
    a.retracted = vec![0];
    let h = store.reconcile(CH, &a, 4);
    assert_eq!(shape(&h), vec!["user:B", "agent:same", "ledger:b"]);
    assert!(store.map[CH].entries.iter().all(|e| e.seq.is_some()));
}
