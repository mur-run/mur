//! Lint for a hand-written `procedure:`: a step whose `task` names another
//! step's id without listing it in `depends_on`.
//!
//! The DAG executor threads in the output of `depends_on` steps ONLY, so a
//! task that says "if tally-1 says PASS…" while not depending on `tally-1`
//! never sees that output and silently guesses. The check is a heuristic on
//! free text — an id that is also an ordinary word (`plan`, `data`) can match
//! prose — so callers report it as a warning and never refuse the fleet.

use std::collections::{HashMap, HashSet};

use super::Fleet;

/// One step whose task mentions steps it does not depend on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndeclaredStepRefs {
    /// The step whose `task` carries the mentions.
    pub step: String,
    /// Mentioned step ids missing from its `depends_on`, in procedure order.
    pub missing: Vec<String>,
}

impl Fleet {
    /// Steps whose `task` mentions another step id that is not in their
    /// `depends_on`. A mention of a step that itself (transitively) depends on
    /// the mentioning step is left out: declaring it would make a cycle, so
    /// it is a forward reference, not a missing edge. Empty when the
    /// procedure is empty or clean.
    pub fn undeclared_step_refs(&self) -> Vec<UndeclaredStepRefs> {
        let ids: Vec<&str> = self.procedure.iter().map(|s| s.id.as_str()).collect();
        let mut out = Vec::new();
        for step in &self.procedure {
            let declared: HashSet<&str> = step.depends_on.iter().map(String::as_str).collect();
            let downstream = self.dependents_of(&step.id);
            let missing: Vec<String> = ids
                .iter()
                .filter(|id| **id != step.id && !id.trim().is_empty())
                .filter(|id| !declared.contains(**id) && !downstream.contains(**id))
                .filter(|id| mentions_id(&step.task, id))
                .map(|id| (*id).to_string())
                .collect();
            if !missing.is_empty() {
                out.push(UndeclaredStepRefs {
                    step: step.id.clone(),
                    missing,
                });
            }
        }
        out
    }

    /// Every step that transitively depends on `root`.
    fn dependents_of(&self, root: &str) -> HashSet<&str> {
        let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
        for s in &self.procedure {
            for d in &s.depends_on {
                children.entry(d.as_str()).or_default().push(s.id.as_str());
            }
        }
        let mut seen = HashSet::new();
        let mut stack = vec![root];
        while let Some(cur) = stack.pop() {
            for &c in children.get(cur).into_iter().flatten() {
                if seen.insert(c) {
                    stack.push(c);
                }
            }
        }
        seen
    }
}

/// Whether `id` occurs in `text` as a whole token: the characters on either
/// side are not part of an id (`[A-Za-z0-9_-]`), so `tally-1` does not match
/// inside `tally-10` or `pre-tally-1`.
fn mentions_id(text: &str, id: &str) -> bool {
    let is_id_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    text.match_indices(id).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + id.len()..].chars().next();
        !before.is_some_and(is_id_char) && !after.is_some_and(is_id_char)
    })
}

#[cfg(test)]
#[path = "fleet_step_refs_tests.rs"]
mod tests;
