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
    /// The subset of `missing` whose own task mentions `step` back. Each edge
    /// alone is acyclic, but adding both would make a cycle, so the author
    /// must pick a direction.
    pub mutual: Vec<String>,
}

impl Fleet {
    /// Steps whose `task` mentions another step id that is not in their
    /// `depends_on`. A mention of a step that itself (transitively) depends on
    /// the mentioning step is left out: declaring it would make a cycle, so
    /// it is a forward reference, not a missing edge. Empty when the
    /// procedure is empty or clean.
    pub fn undeclared_step_refs(&self) -> Vec<UndeclaredStepRefs> {
        let ids: Vec<&str> = self
            .procedure
            .iter()
            .map(|s| s.id.as_str())
            .filter(|id| !id.trim().is_empty())
            .collect();
        let children = self.children();
        let mut out: Vec<UndeclaredStepRefs> = Vec::new();
        for step in &self.procedure {
            let declared: HashSet<&str> = step.depends_on.iter().map(String::as_str).collect();
            let downstream = dependents_of(&children, &step.id);
            let missing: Vec<String> = mentioned_ids(&step.task, &ids)
                .into_iter()
                .filter(|id| *id != step.id && !declared.contains(id) && !downstream.contains(id))
                .map(str::to_string)
                .collect();
            if !missing.is_empty() {
                out.push(UndeclaredStepRefs {
                    step: step.id.clone(),
                    missing,
                    mutual: Vec::new(),
                });
            }
        }
        let edges: HashSet<(String, String)> = out
            .iter()
            .flat_map(|r| r.missing.iter().map(|m| (r.step.clone(), m.clone())))
            .collect();
        for r in &mut out {
            r.mutual = r
                .missing
                .iter()
                .filter(|m| edges.contains(&((*m).clone(), r.step.clone())))
                .cloned()
                .collect();
        }
        out
    }

    /// Step id -> the steps that list it in `depends_on`.
    fn children(&self) -> HashMap<&str, Vec<&str>> {
        let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
        for s in &self.procedure {
            for d in &s.depends_on {
                children.entry(d.as_str()).or_default().push(s.id.as_str());
            }
        }
        children
    }
}

/// Every step that transitively depends on `root`.
fn dependents_of<'a>(children: &HashMap<&'a str, Vec<&'a str>>, root: &str) -> HashSet<&'a str> {
    let mut seen = HashSet::new();
    let mut stack: Vec<&str> = vec![root];
    while let Some(cur) = stack.pop() {
        for &c in children.get(cur).into_iter().flatten() {
            if seen.insert(c) {
                stack.push(c);
            }
        }
    }
    seen
}

/// The ids (in `ids` order) that occur in `text` as whole tokens. A token
/// boundary is any character outside `[A-Za-z0-9_-]`, so `tally-1` does not
/// match inside `tally-10` or `pre-tally-1`. Step ids have no format rule and
/// may contain other characters (`build.v2`), so an occurrence that lies
/// inside an occurrence of a longer mentioned id is not counted: `build.v2`
/// is not also a mention of `build`.
fn mentioned_ids<'a>(text: &str, ids: &[&'a str]) -> Vec<&'a str> {
    let spans: Vec<Vec<(usize, usize)>> = ids.iter().map(|id| token_spans(text, id)).collect();
    ids.iter()
        .enumerate()
        .filter(|(i, _)| {
            spans[*i].iter().any(|&(a, b)| {
                !spans.iter().enumerate().any(|(j, other)| {
                    j != *i
                        && other
                            .iter()
                            .any(|&(oa, ob)| ob - oa > b - a && oa <= a && b <= ob)
                })
            })
        })
        .map(|(_, id)| *id)
        .collect()
}

/// Byte spans of `id` in `text` that are not flanked by id characters.
/// Overlapping occurrences are all reported (`a.a.a` occurs at 0 and 2 in
/// `a.a.a.a`); `match_indices` would skip the second, and a shorter id lying
/// inside it would then be counted as a mention of its own.
fn token_spans(text: &str, id: &str) -> Vec<(usize, usize)> {
    let is_id_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let mut spans = Vec::new();
    if id.is_empty() {
        return spans;
    }
    let mut from = 0;
    while let Some(rel) = text[from..].find(id) {
        let at = from + rel;
        let end = at + id.len();
        let before = text[..at].chars().next_back();
        let after = text[end..].chars().next();
        if !before.is_some_and(is_id_char) && !after.is_some_and(is_id_char) {
            spans.push((at, end));
        }
        // Step one character, not past the match, so overlaps are found.
        from = at + text[at..].chars().next().map_or(1, char::len_utf8);
    }
    spans
}

#[cfg(test)]
#[path = "fleet_step_refs_tests.rs"]
mod tests;
