//! The in-scope calls the runtime sent to a client, keyed by the `hitl_id` it
//! sent: eligible ones (`reviewer_eligible`) and excluded ones
//! (`reviewer_ineligible`). The CLI's shadow runner asks about a call by id
//! (`hitl/shadow_verdict`, `hitl/shadow_skip`) and the runtime answers from
//! here, never from what the CLI says the call was: the paths the reviewer
//! sees, and the reason a call was excluded, are the ones the gate computed.

use std::collections::VecDeque;
use std::sync::Mutex;

use mur_common::hitl::reviewer::IneligibleReason;

use super::batch::{EligibleCall, ReviewerTriage};

/// Entries kept. An ask the human leaves open longer than this many later asks
/// simply gets no shadow record, which is the safe direction.
pub const REGISTRY_CAP: usize = 256;

/// A registered call, as the gate triaged it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Registered {
    Eligible(EligibleCall),
    /// The gate's reason and its detail, recorded as computed.
    NotEligible(IneligibleReason, Option<String>),
}

/// Which kind an id holds, without taking it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Peek {
    Eligible,
    NotEligible,
    /// Registered and already taken.
    Spent,
    /// Never registered (or aged out before it was taken).
    Unknown,
}

#[derive(Default)]
pub struct ReviewerRegistry {
    /// `(hitl_id, action_hash, call)`, oldest first.
    entries: Mutex<VecDeque<(String, String, Registered)>>,
    /// Ids already taken, oldest first, same cap. Lets a repeat ask be told
    /// apart from an id the runtime never marked. Shared by both methods, so
    /// a gate gets one record whichever method asks first.
    spent: Mutex<VecDeque<String>>,
}

impl ReviewerRegistry {
    /// Register `call` under `hitl_id`. `OutOfScope` is not registered.
    pub fn insert(&self, hitl_id: &str, action_hash: &str, call: &ReviewerTriage) {
        let reg = match call {
            ReviewerTriage::Eligible(c) => Registered::Eligible(c.clone()),
            ReviewerTriage::NotEligible(r, d) => Registered::NotEligible(*r, d.clone()),
            ReviewerTriage::OutOfScope => return,
        };
        let mut q = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        q.push_back((hitl_id.to_string(), action_hash.to_string(), reg));
        while q.len() > REGISTRY_CAP {
            q.pop_front();
        }
    }

    pub fn peek(&self, hitl_id: &str) -> Peek {
        let q = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        match q.iter().find(|(id, _, _)| id == hitl_id) {
            Some((_, _, Registered::Eligible(_))) => Peek::Eligible,
            Some((_, _, Registered::NotEligible(..))) => Peek::NotEligible,
            None if self.spent(hitl_id) => Peek::Spent,
            None => Peek::Unknown,
        }
    }

    /// Remove and return `(action_hash, call)` for an eligible `hitl_id`. A
    /// not-eligible entry is left in place: a verdict is never written for a
    /// call the gate excluded.
    pub fn take_eligible(&self, hitl_id: &str) -> Option<(String, EligibleCall)> {
        self.take_if(hitl_id, |r| matches!(r, Registered::Eligible(_)))
            .map(|(h, r)| match r {
                Registered::Eligible(c) => (h, c),
                Registered::NotEligible(..) => unreachable!("filtered above"),
            })
    }

    /// Remove and return `(action_hash, call)` for `hitl_id`, either kind.
    pub fn take_any(&self, hitl_id: &str) -> Option<(String, Registered)> {
        self.take_if(hitl_id, |_| true)
    }

    fn take_if(
        &self,
        hitl_id: &str,
        want: impl Fn(&Registered) -> bool,
    ) -> Option<(String, Registered)> {
        let mut q = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let at = q.iter().position(|(id, _, r)| id == hitl_id && want(r))?;
        let taken = q.remove(at).map(|(_, hash, r)| (hash, r));
        drop(q);
        let mut s = self.spent.lock().unwrap_or_else(|e| e.into_inner());
        s.push_back(hitl_id.to_string());
        while s.len() > REGISTRY_CAP {
            s.pop_front();
        }
        taken
    }

    /// Whether `hitl_id` was registered and has already been taken.
    pub fn spent(&self, hitl_id: &str) -> bool {
        let s = self.spent.lock().unwrap_or_else(|e| e.into_inner());
        s.iter().any(|id| id == hitl_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(n: u64) -> ReviewerTriage {
        ReviewerTriage::Eligible(EligibleCall {
            paths: vec![format!("/t/{n}").into()],
            bytes: Some(n),
            track_root: "/t".into(),
            cwd: "/t".into(),
        })
    }

    fn excluded() -> ReviewerTriage {
        ReviewerTriage::NotEligible(IneligibleReason::UnparsedCommand, None)
    }

    #[test]
    fn insert_past_the_cap_drops_the_oldest() {
        let r = ReviewerRegistry::default();
        for i in 0..=REGISTRY_CAP as u64 {
            r.insert(&format!("id{i}"), "h", &call(i));
        }
        assert!(r.take_eligible("id0").is_none(), "oldest dropped");
        assert!(r.take_eligible(&format!("id{REGISTRY_CAP}")).is_some());
    }

    #[test]
    fn take_removes_and_returns_the_hash() {
        let r = ReviewerRegistry::default();
        r.insert("id", "hash-1", &call(7));
        let (hash, c) = r.take_eligible("id").expect("present");
        assert_eq!(hash, "hash-1");
        assert_eq!(c.bytes, Some(7));
        assert!(r.take_eligible("id").is_none(), "taken once");
        assert!(r.spent("id"));
        assert!(!r.spent("never-registered"));
    }

    #[test]
    fn out_of_scope_is_not_registered() {
        let r = ReviewerRegistry::default();
        r.insert("id", "h", &ReviewerTriage::OutOfScope);
        assert_eq!(r.peek("id"), Peek::Unknown);
    }

    #[test]
    fn take_eligible_refuses_and_keeps_a_not_eligible_entry() {
        let r = ReviewerRegistry::default();
        r.insert("id", "h", &excluded());
        assert!(r.take_eligible("id").is_none());
        assert_eq!(r.peek("id"), Peek::NotEligible, "still there");
        assert!(!r.spent("id"));
        let (h, got) = r.take_any("id").expect("take_any takes it");
        assert_eq!(h, "h");
        assert_eq!(
            got,
            Registered::NotEligible(IneligibleReason::UnparsedCommand, None)
        );
        assert_eq!(r.peek("id"), Peek::Spent);
    }

    #[test]
    fn spent_is_shared_across_both_takes() {
        let r = ReviewerRegistry::default();
        r.insert("id", "h", &call(1));
        assert_eq!(r.peek("id"), Peek::Eligible);
        assert!(r.take_any("id").is_some());
        assert!(r.take_eligible("id").is_none(), "a skip spends the verdict");
        assert_eq!(r.peek("id"), Peek::Spent);
    }
}
