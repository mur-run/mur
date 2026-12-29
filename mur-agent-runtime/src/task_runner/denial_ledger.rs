//! #2581 part 2: refusals that outlive the turn they happened in.
//!
//! A refused call ends an ordinary turn (`hitl_approval_required` /
//! `hitl_denied`), and a delegated turn withdraws every exec tool (#2587), so
//! the retry that matters comes in the NEXT turn of the same conversation.
//! A conversation is the channel a turn names, else the chain of turns linked
//! by `context.task_id`. Refusals belong to the conversation, not to the turn:
//! the next turn does not always name one that was cancelled or whose
//! connection failed, and must still know what was refused in it.
//!
//! A parent that is no turn MUR knows names the conversation itself. A chat
//! with no earlier turn to name, such as one just reloaded, sends its channel's
//! id there, so it finds what was refused in that channel before.
//!
//! A turn with neither a channel nor a parent, such as a one-shot `mur agent
//! send`, is a new conversation and starts empty. A refusal is dropped once a
//! person allows the call (`tools/guarded/denial_escalation.rs`).
//!
//! Memory only. A restart forgets every refusal, and ends every `mur pty`
//! terminal with it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

/// Conversations kept. The one idle longest goes first.
pub(crate) const MAX_CONVERSATIONS: usize = 1024;
/// Turns whose conversation is known. More than [`MAX_CONVERSATIONS`], because
/// every turn has one and few conversations hold a refusal.
const MAX_TURNS: usize = 8 * MAX_CONVERSATIONS;

/// One refused call nobody has approved since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refusal {
    /// What approving the call is matched on.
    pub key: String,
    /// Lifts every interpreter call. False for a refused `mur pty send` that
    /// was not `Destructive` itself: it lifts only other `send`s.
    pub lifts_others: bool,
    /// The call as a later question names it: masked, on one line and short.
    pub what: String,
    pub by: RefusedBy,
}

/// Who or what refused a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefusedBy {
    /// A person's no, a remembered one, or nobody there to answer.
    Approval,
    /// A safety hook's rule, so nobody was asked.
    Rule,
    /// A safety hook that failed, so nobody was asked and no rule decided.
    FailedCheck,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Conversation {
    /// By its channel, or by what a client sent in place of an earlier turn.
    Named(String),
    /// Numbered, not named after its first turn: a client picks a turn's id
    /// and may use one again.
    Thread(u64),
}

/// What is kept of one conversation.
#[derive(Default, Clone)]
struct Kept {
    refusals: Vec<Refusal>,
    /// A person denied a call and has approved none since. The reviewer (spec
    /// §4 rule 5) never sees a call while this is set.
    reviewer_held: bool,
}

impl Kept {
    /// Keep `refusal`, as the newest.
    fn refuse(&mut self, mut refusal: Refusal) {
        if let Some(i) = self.refusals.iter().position(|r| r.key == refusal.key) {
            refusal.lifts_others |= self.refusals.remove(i).lifts_others;
        }
        self.refusals.push(refusal);
    }
}

#[derive(Default)]
struct Inner {
    /// turn task id → its conversation.
    turns: HashMap<String, Conversation>,
    /// The keys of `turns`, oldest first.
    turn_order: VecDeque<String>,
    /// Conversations with something to keep, the one used last at the back.
    kept: VecDeque<(Conversation, Kept)>,
    threads: u64,
}

impl Inner {
    fn new_thread(&mut self) -> Conversation {
        self.threads += 1;
        Conversation::Thread(self.threads)
    }

    fn join(&mut self, turn: &str, conversation: Conversation) {
        if self.turns.insert(turn.into(), conversation).is_none() {
            self.make_room();
            self.turn_order.push_back(turn.into());
        }
    }

    /// Forget one turn once there are [`MAX_TURNS`]: the oldest whose
    /// conversation keeps nothing, else the oldest that has a later one in its
    /// conversation. The next message names the latest turn; if that were
    /// forgotten, it would start a new conversation without the refusals.
    fn make_room(&mut self) {
        if self.turn_order.len() < MAX_TURNS {
            return;
        }
        let kept: HashSet<_> = self.kept.iter().map(|(c, _)| c).collect();
        let of = |turn: &String| self.turns.get(turn);
        let mut turns = self.turn_order.iter();
        let idle = turns.position(|t| of(t).is_none_or(|c| !kept.contains(c)));
        let oldest = idle.or_else(|| {
            let mut left: HashMap<_, usize> = HashMap::new();
            for turn in &self.turn_order {
                *left.entry(of(turn)).or_default() += 1;
            }
            self.turn_order.iter().position(|t| left[&of(t)] > 1)
        });
        if let Some(old) = self.turn_order.remove(oldest.unwrap_or(0)) {
            self.turns.remove(&old);
        }
    }

    /// The conversation of `turn`. An id nothing is known of names its own. So
    /// does one that something is kept under: a client may give a turn the id of
    /// a channel, which must not hide what was refused there.
    fn conversation_of(&self, turn: &str) -> Conversation {
        let named = Conversation::Named(turn.into());
        match self.turns.get(turn) {
            Some(known) if self.kept(&named).is_none() => known.clone(),
            _ => named,
        }
    }

    fn kept(&self, conversation: &Conversation) -> Option<&Kept> {
        let found = self.kept.iter().find(|(c, _)| c == conversation);
        found.map(|(_, kept)| kept)
    }

    fn kept_for(&self, turn: &str) -> Option<&Kept> {
        self.kept(&self.conversation_of(turn))
    }

    /// Change what is kept of `conversation`, which is now the one used last.
    fn update(&mut self, conversation: Conversation, change: impl FnOnce(&mut Kept)) {
        let at = self.kept.iter().position(|(c, _)| *c == conversation);
        let found = at.and_then(|i| self.kept.remove(i));
        let mut kept = found.map(|(_, kept)| kept).unwrap_or_default();
        change(&mut kept);
        if kept.refusals.is_empty() && !kept.reviewer_held {
            return;
        }
        self.kept.push_back((conversation, kept));
        if self.kept.len() > MAX_CONVERSATIONS {
            self.kept.pop_front();
        }
    }
}

/// Shared between the runner (turn start) and the gate (arm / read / clear).
#[derive(Clone, Default)]
pub(crate) struct DenialLedger(Arc<Mutex<Inner>>);

impl DenialLedger {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn update(&self, turn: &str, change: impl FnOnce(&mut Kept)) {
        let mut g = self.lock();
        let conversation = g.conversation_of(turn);
        g.update(conversation, change);
    }

    /// Turn `turn` starts, in `channel` or else where `parent` was.
    pub(crate) fn begin_turn(&self, turn: &str, parent: Option<&str>, channel: Option<&str>) {
        let mut g = self.lock();
        let parent = parent.filter(|p| !p.is_empty());
        let continued = parent.map(|p| g.conversation_of(p));
        let own = match (channel, &continued) {
            (Some(id), _) => Conversation::Named(id.into()),
            (None, Some(thread)) => thread.clone(),
            (None, None) => g.new_thread(),
        };
        // What was refused in a thread still counts once a channel continues it.
        let elsewhere = continued.filter(|c| *c != own);
        let brought = elsewhere.and_then(|c| g.kept(&c).cloned());
        g.join(turn, own.clone());
        g.update(own, |kept| {
            let brought = brought.unwrap_or_default();
            kept.reviewer_held |= brought.reviewer_held;
            brought.refusals.into_iter().for_each(|r| kept.refuse(r));
        });
    }

    /// Record a refused call in the conversation of `turn`.
    pub(crate) fn record(&self, turn: &str, refusal: Refusal) {
        self.update(turn, |kept| kept.refuse(refusal));
    }

    /// The refusals still open in the conversation of `turn`.
    pub(crate) fn open(&self, turn: &str) -> Vec<Refusal> {
        let g = self.lock();
        g.kept_for(turn).map_or(Vec::new(), |k| k.refusals.clone())
    }

    /// Close `cleared` in the conversation of `turn`: a person approved them.
    pub(crate) fn clear(&self, turn: &str, cleared: &[String]) {
        self.update(turn, |k| k.refusals.retain(|r| !cleared.contains(&r.key)));
    }

    /// A person denied a call in `turn`: its conversation is off the reviewer's
    /// path until a person approves something (spec §4 rule 5).
    pub(crate) fn hold_reviewer(&self, turn: &str) {
        self.update(turn, |kept| kept.reviewer_held = true);
    }

    /// A person approved a call in `turn`, which ends the hold.
    pub(crate) fn release_reviewer(&self, turn: &str) {
        self.update(turn, |kept| kept.reviewer_held = false);
    }

    pub(crate) fn reviewer_held(&self, turn: &str) -> bool {
        self.lock().kept_for(turn).is_some_and(|k| k.reviewer_held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(key: &str) -> Refusal {
        Refusal {
            key: key.into(),
            lifts_others: true,
            what: "rm -rf /srv/x".into(),
            by: RefusedBy::Approval,
        }
    }

    #[test]
    fn a_child_inherits_and_a_stranger_does_not() {
        let l = DenialLedger::default();
        l.record("t1", refusal("h"));
        l.begin_turn("t2", Some("t1"), None);
        l.begin_turn("x1", None, None);
        l.begin_turn("y1", Some("unknown"), None);
        assert_eq!(l.open("t2"), vec![refusal("h")]);
        assert!(l.open("x1").is_empty());
        assert!(l.open("y1").is_empty());
    }

    #[test]
    fn a_cleared_record_is_not_inherited() {
        let l = DenialLedger::default();
        l.record("t1", refusal("h"));
        l.begin_turn("t2", Some("t1"), None);
        l.clear("t2", &["h".into()]);
        l.begin_turn("t3", Some("t2"), None);
        assert!(l.open("t3").is_empty());
    }

    /// A cancelled turn, or one whose connection failed.
    #[test]
    fn a_turn_the_next_one_does_not_name_keeps_its_refusals() {
        let l = DenialLedger::default();
        l.begin_turn("t1", None, None);
        l.begin_turn("lost", Some("t1"), None);
        l.record("lost", refusal("h"));
        l.hold_reviewer("lost");
        l.begin_turn("t2", Some("t1"), None);
        assert_eq!(l.open("t2"), vec![refusal("h")]);
        assert!(l.reviewer_held("t2"));

        // The first turn of a channel has no turn before it to name.
        l.begin_turn("c1", None, Some("ch"));
        l.record("c1", refusal("h"));
        l.begin_turn("c2", None, Some("ch"));
        l.begin_turn("other", None, Some("ch2"));
        assert_eq!(l.open("c2"), vec![refusal("h")]);
        assert!(l.open("other").is_empty());

        // `murmur` names the channel itself; the Hub opens the same one.
        l.begin_turn("hub", Some("ch"), None);
        assert_eq!(l.open("hub"), vec![refusal("h")]);
    }

    #[test]
    fn a_thread_a_channel_continues_brings_its_refusals() {
        let l = DenialLedger::default();
        l.record("t1", refusal("h"));
        l.hold_reviewer("t1");
        l.begin_turn("c1", Some("t1"), Some("ch"));
        l.begin_turn("c2", None, Some("ch"));
        assert_eq!(l.open("c2"), vec![refusal("h")]);
        assert!(l.reviewer_held("c2"));
    }

    #[test]
    fn a_reused_turn_id_starts_empty_and_ends_nothing_of_the_first() {
        let l = DenialLedger::default();
        l.begin_turn("same", None, None);
        l.record("same", refusal("h"));
        l.begin_turn("t2", Some("same"), None);
        l.begin_turn("same", None, None);
        assert!(l.open("same").is_empty());
        assert_eq!(l.open("t2"), vec![refusal("h")]);
    }

    #[test]
    fn the_reviewer_hold_lasts_until_an_approval_and_never_crosses_conversations() {
        let l = DenialLedger::default();
        l.hold_reviewer("t1");
        l.begin_turn("t2", Some("t1"), None);
        l.begin_turn("x1", None, None);
        assert!(l.reviewer_held("t2"), "a later turn is held too");
        assert!(!l.reviewer_held("x1"), "a new conversation starts free");
        l.release_reviewer("t2");
        l.begin_turn("t3", Some("t2"), None);
        assert!(!l.reviewer_held("t3"));
    }

    #[test]
    fn what_is_kept_is_bounded_and_the_conversation_idle_longest_goes_first() {
        let l = DenialLedger::default();
        l.record("busy", refusal("h"));
        l.record("idle", refusal("h"));
        l.begin_turn("busy-2", Some("busy"), None);
        for i in 0..MAX_CONVERSATIONS - 1 {
            l.record(&format!("t{i}"), refusal("h"));
        }
        assert!(l.open("idle").is_empty());
        assert_eq!(l.open("busy-2").len(), 1);

        for i in 0..=MAX_TURNS {
            l.begin_turn(&format!("n{i}"), None, None);
        }
        assert_eq!(l.open("busy-2").len(), 1, "other turns do not end it");
        let g = l.lock();
        assert_eq!((g.turns.len(), g.turn_order.len()), (MAX_TURNS, MAX_TURNS));
    }

    /// One conversation with a refusal and more turns than are kept.
    #[test]
    fn a_long_conversation_is_bounded_and_keeps_its_refusals() {
        let l = DenialLedger::default();
        l.record("n0", refusal("h"));
        for i in 1..=MAX_TURNS + 1 {
            l.begin_turn(&format!("n{i}"), Some(&format!("n{}", i - 1)), None);
        }
        assert_eq!(l.open(&format!("n{}", MAX_TURNS + 1)).len(), 1);
        assert!(l.open("n1").is_empty(), "the oldest turn went");
        assert_eq!(l.lock().turns.len(), MAX_TURNS);
    }

    #[test]
    fn a_long_conversation_does_not_push_out_the_refusals_of_another() {
        let l = DenialLedger::default();
        l.begin_turn("a1", None, None);
        l.record("a1", refusal("a"));
        l.begin_turn("b0", None, None);
        l.record("b0", refusal("b"));
        let last = MAX_TURNS + 8;
        for i in 1..=last {
            l.begin_turn(&format!("b{i}"), Some(&format!("b{}", i - 1)), None);
        }
        l.begin_turn("a2", Some("a1"), None);
        assert_eq!(l.open("a2"), vec![refusal("a")]);
        // The newest two stay: the next message names the one before a lost turn.
        for i in [last, last - 1] {
            assert_eq!(l.open(&format!("b{i}")), vec![refusal("b")]);
        }
    }

    #[test]
    fn a_turn_with_the_id_of_a_channel_does_not_hide_its_refusals() {
        let l = DenialLedger::default();
        l.begin_turn("t1", None, Some("ch"));
        l.record("t1", refusal("h"));
        l.begin_turn("ch", None, None);
        l.begin_turn("reloaded", Some("ch"), None);
        assert_eq!(l.open("reloaded"), vec![refusal("h")]);
    }

    #[test]
    fn an_empty_parent_names_no_conversation() {
        let l = DenialLedger::default();
        l.begin_turn("t1", Some(""), None);
        l.record("t1", refusal("h"));
        l.begin_turn("t2", Some(""), None);
        assert!(l.open("t2").is_empty());
    }

    /// What the Hub, the phone and plain mode do without an earlier turn: they
    /// name the chat itself, the same way every time.
    #[test]
    fn turns_that_name_the_same_unknown_parent_are_one_conversation() {
        let l = DenialLedger::default();
        l.begin_turn("lost", Some("chat-1"), None);
        l.record("lost", refusal("h"));
        l.begin_turn("t2", Some("chat-1"), None);
        l.begin_turn("t3", Some("t2"), None);
        l.begin_turn("reloaded", Some("chat-1"), None);
        l.begin_turn("other", Some("chat-2"), None);
        for turn in ["t2", "t3", "reloaded"] {
            assert_eq!(l.open(turn), vec![refusal("h")], "{turn}");
        }
        assert!(l.open("other").is_empty());
    }
}
