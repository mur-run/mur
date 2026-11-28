//! The calls the runtime marked `reviewer_eligible`, keyed by the `hitl_id` it
//! sent. The CLI's shadow runner asks about a call by id (`hitl/shadow_verdict`)
//! and the runtime answers from here, never from what the CLI says the call was:
//! the paths the reviewer sees are the ones the gate computed.

use std::collections::VecDeque;
use std::sync::Mutex;

use super::batch::EligibleCall;

/// Entries kept. An ask the human leaves open longer than this many later asks
/// simply gets no shadow verdict, which is the safe direction.
pub const REGISTRY_CAP: usize = 256;

#[derive(Default)]
pub struct ReviewerRegistry {
    /// `(hitl_id, action_hash, call)`, oldest first.
    entries: Mutex<VecDeque<(String, String, EligibleCall)>>,
    /// Ids already taken, oldest first, same cap. Lets a repeat ask be told
    /// apart from an id the runtime never marked.
    spent: Mutex<VecDeque<String>>,
}

impl ReviewerRegistry {
    pub fn insert(&self, hitl_id: &str, action_hash: &str, call: &EligibleCall) {
        let mut q = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        q.push_back((hitl_id.to_string(), action_hash.to_string(), call.clone()));
        while q.len() > REGISTRY_CAP {
            q.pop_front();
        }
    }

    /// Remove and return `(action_hash, call)` for `hitl_id`.
    pub fn take(&self, hitl_id: &str) -> Option<(String, EligibleCall)> {
        let mut q = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let at = q.iter().position(|(id, _, _)| id == hitl_id)?;
        let taken = q.remove(at).map(|(_, hash, call)| (hash, call));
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

    fn call(n: u64) -> EligibleCall {
        EligibleCall {
            paths: vec![format!("/t/{n}").into()],
            bytes: Some(n),
        }
    }

    #[test]
    fn insert_past_the_cap_drops_the_oldest() {
        let r = ReviewerRegistry::default();
        for i in 0..=REGISTRY_CAP as u64 {
            r.insert(&format!("id{i}"), "h", &call(i));
        }
        assert!(r.take("id0").is_none(), "oldest dropped");
        assert!(r.take(&format!("id{REGISTRY_CAP}")).is_some());
    }

    #[test]
    fn take_removes_and_returns_the_hash() {
        let r = ReviewerRegistry::default();
        r.insert("id", "hash-1", &call(7));
        let (hash, c) = r.take("id").expect("present");
        assert_eq!(hash, "hash-1");
        assert_eq!(c.bytes, Some(7));
        assert!(r.take("id").is_none(), "taken once");
        assert!(r.spent("id"));
        assert!(!r.spent("never-registered"));
    }
}
