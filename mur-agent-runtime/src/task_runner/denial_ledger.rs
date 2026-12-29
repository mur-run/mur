//! #2581 part 2: refusals that outlive the turn they happened in.
//!
//! A refused call ends an ordinary turn (`hitl_approval_required` /
//! `hitl_denied`), and a delegated turn withdraws every exec tool (#2587), so
//! the retry that matters comes in the NEXT turn of the same conversation.
//! A conversation is the chain of turns linked by `context.task_id` (each
//! turn names the one it continues; a failed turn is threaded too, #2071).
//!
//! Each turn holds the keys of the `Destructive` calls refused in
//! it or inherited from its parent. A turn with no parent — a new
//! conversation, or a one-shot `mur agent send` — starts empty, so another
//! conversation never inherits. A record is dropped once the decision store
//! holds an allow for it (see `tools/guarded/denial_escalation.rs`).
//!
//! Records stay after their turn ends: the next turn has to find them. The
//! ledger keeps at most [`MAX_TURNS`] turns' records, oldest first out.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

/// Turns whose records are kept. A conversation only ever reads its direct
/// parent, so this bounds memory without forgetting anything a live
/// conversation can still reach.
pub(crate) const MAX_TURNS: usize = 1024;

/// One refused call nobody has approved since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refusal {
    /// What approving the call is matched on.
    pub key: String,
    /// Also lifts other calls. False for a refused `mur pty send` that was
    /// not `Destructive` itself: it only keeps asking about the same input.
    pub lifts_others: bool,
    /// What a refused `mur pty send` would have run. A later `send` that runs
    /// any of it asks again; it takes an approval of `key` to end that.
    pub typed: Vec<TypedCommand>,
}

/// One command typed into a terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TypedCommand {
    /// The name the terminal was asked for, `None` when MUR cannot tell.
    pub terminal: Option<String>,
    /// Hashed, because what is typed may be a password.
    pub hash: String,
}

impl TypedCommand {
    /// May both be the same command in the same terminal?
    pub(crate) fn may_be(&self, other: &Self) -> bool {
        self.hash == other.hash
            && (self.terminal == other.terminal
                || self.terminal.is_none()
                || other.terminal.is_none())
    }
}

#[derive(Default)]
struct Inner {
    /// turn task id → refusals still open in that turn.
    open: HashMap<String, Vec<Refusal>>,
    /// Insertion order of `open`'s keys, for eviction.
    order: VecDeque<String>,
    /// Turns whose conversation has a human deny nobody has since answered
    /// with an approval. Inherited like `open`; the reviewer (spec §4 rule 5)
    /// never sees a call while this is set. Oldest first, capped at
    /// [`MAX_TURNS`] like `open`.
    held: VecDeque<String>,
}

/// Shared between the runner (turn start) and the gate (arm / read / clear).
#[derive(Clone, Default)]
pub(crate) struct DenialLedger(Arc<Mutex<Inner>>);

impl DenialLedger {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Turn `turn` starts: it carries `parent`'s open records, or none.
    pub(crate) fn begin_turn(&self, turn: &str, parent: Option<&str>) {
        let mut g = self.lock();
        let inherited = parent.and_then(|p| g.open.get(p).cloned());
        if parent.is_some_and(|p| g.held.iter().any(|h| h == p)) {
            hold(&mut g, turn);
        } else {
            g.held.retain(|h| h != turn);
        }
        match inherited {
            Some(hashes) if !hashes.is_empty() => put(&mut g, turn, hashes),
            _ => {
                g.open.remove(turn);
            }
        }
    }

    /// Record a refused call in `turn`.
    pub(crate) fn record(&self, turn: &str, refusal: Refusal) {
        let mut g = self.lock();
        let mut open = g.open.get(turn).cloned().unwrap_or_default();
        match open.iter_mut().find(|r| r.key == refusal.key) {
            Some(r) => {
                r.lifts_others |= refusal.lifts_others;
                for t in refusal.typed {
                    if !r.typed.contains(&t) {
                        r.typed.push(t);
                    }
                }
            }
            None => open.push(refusal),
        }
        put(&mut g, turn, open);
    }

    /// A human denied a call in `turn`: its conversation is off the reviewer's
    /// path until a human approves something (spec §4 rule 5).
    pub(crate) fn hold_reviewer(&self, turn: &str) {
        hold(&mut self.lock(), turn);
    }

    /// A human approved a call in `turn`: the hold ends for this and later turns.
    pub(crate) fn release_reviewer(&self, turn: &str) {
        self.lock().held.retain(|h| h != turn);
    }

    /// Is the reviewer held off `turn`?
    pub(crate) fn reviewer_held(&self, turn: &str) -> bool {
        self.lock().held.iter().any(|h| h == turn)
    }

    /// The records open in `turn`.
    pub(crate) fn open(&self, turn: &str) -> Vec<Refusal> {
        self.lock().open.get(turn).cloned().unwrap_or_default()
    }

    /// Close `cleared` in `turn` (the human approved them). Later turns of
    /// this conversation inherit what is left.
    pub(crate) fn clear(&self, turn: &str, cleared: &[String]) {
        let mut g = self.lock();
        if let Some(hashes) = g.open.get_mut(turn) {
            hashes.retain(|r| !cleared.contains(&r.key));
        }
    }
}

fn hold(g: &mut Inner, turn: &str) {
    if !g.held.iter().any(|h| h == turn) {
        g.held.push_back(turn.to_string());
    }
    while g.held.len() > MAX_TURNS {
        g.held.pop_front();
    }
}

fn put(g: &mut Inner, turn: &str, hashes: Vec<Refusal>) {
    if g.open.insert(turn.to_string(), hashes).is_none() {
        g.order.push_back(turn.to_string());
    }
    while g.order.len() > MAX_TURNS {
        if let Some(old) = g.order.pop_front() {
            g.open.remove(&old);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(key: String) -> Refusal {
        Refusal {
            key,
            lifts_others: true,
            typed: Vec::new(),
        }
    }

    #[test]
    fn a_child_inherits_and_a_stranger_does_not() {
        let l = DenialLedger::default();
        l.record("t1", refusal("h".into()));
        l.begin_turn("t2", Some("t1"));
        l.begin_turn("x1", None);
        l.begin_turn("y1", Some("unknown"));
        assert_eq!(l.open("t2"), vec![refusal("h".into())]);
        assert!(l.open("x1").is_empty());
        assert!(l.open("y1").is_empty());
    }

    #[test]
    fn a_cleared_record_is_not_inherited() {
        let l = DenialLedger::default();
        l.record("t1", refusal("h".into()));
        l.begin_turn("t2", Some("t1"));
        l.clear("t2", &["h".into()]);
        l.begin_turn("t3", Some("t2"));
        assert!(l.open("t3").is_empty());
    }

    #[test]
    fn the_reviewer_hold_is_inherited_cleared_and_never_crosses_conversations() {
        let l = DenialLedger::default();
        l.hold_reviewer("t1");
        l.begin_turn("t2", Some("t1"));
        l.begin_turn("x1", None);
        assert!(l.reviewer_held("t1"));
        assert!(l.reviewer_held("t2"), "a child turn inherits the hold");
        assert!(!l.reviewer_held("x1"), "a new conversation starts free");
        l.release_reviewer("t2");
        l.begin_turn("t3", Some("t2"));
        assert!(!l.reviewer_held("t3"), "a release is inherited too");
        assert!(
            l.reviewer_held("t1"),
            "the parent's own record is untouched"
        );
    }

    #[test]
    fn the_reviewer_hold_is_bounded() {
        let l = DenialLedger::default();
        for i in 0..=MAX_TURNS {
            l.hold_reviewer(&format!("t{i}"));
        }
        assert!(!l.reviewer_held("t0"), "oldest hold evicted");
        assert!(l.reviewer_held(&format!("t{MAX_TURNS}")));
    }

    #[test]
    fn the_ledger_is_bounded() {
        let l = DenialLedger::default();
        for i in 0..=MAX_TURNS {
            l.record(&format!("t{i}"), refusal("h".into()));
        }
        assert!(l.open("t0").is_empty(), "oldest turn evicted");
        assert_eq!(l.open(&format!("t{MAX_TURNS}")).len(), 1);
    }
}
