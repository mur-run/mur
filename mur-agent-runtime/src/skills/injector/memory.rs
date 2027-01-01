//! Which memories the system prompt holds, and in what form.
//!
//! Only `InjectionPolicy::BestEffort` ones: a permanent instruction is always
//! in the prompt in full and takes no room here.

use mur_common::config::MemoryConfig;
use mur_common::skill::lifecycle::{NoteKind, note_kind};
use mur_common::skill::loader::LoadedSkill;
use std::cmp::Reverse;

/// Stands before the memories that are not in the prompt in full. `recall` is
/// not offered in every turn, so the text does not promise it.
pub(super) const SUMMARIES_HEADER: &str = "Shown as one-line summaries. Before you act on one, \
     read it in full with the `recall` tool (query: its name), if you have it:";

/// Longest summary, in characters: one sentence.
const SUMMARY_MAX_CHARS: usize = 100;

#[derive(Default)]
pub(super) struct Selection {
    pub(super) lines: Vec<String>,
    pub(super) names: Vec<String>,
}

/// Every memory gets a one-line summary first, and only then do full texts
/// take the room that is left, so a long memory never pushes another one out
/// of sight. Rules come before facts: a fact can be looked up when the topic
/// comes up, but nobody looks up a rule they do not know they are breaking.
///
/// The order depends only on what is saved. The prompt cache matches a prefix,
/// so an order that changed from turn to turn would cost a cache miss.
pub(super) fn select(mut memories: Vec<&LoadedSkill>, cfg: &MemoryConfig) -> Selection {
    if cfg.max_in_prompt == 0 || cfg.max_chars == 0 {
        return Selection::default();
    }
    memories.sort_by_key(|m| {
        (
            note_kind(&m.manifest) != Some(NoteKind::Rule),
            Reverse(m.manifest.updated_at),
            m.name.as_str(),
        )
    });

    let mut room = cfg.max_chars.saturating_add(cfg.summary_chars);
    let mut listed = Vec::new();
    for m in memories {
        let full = full_line(m);
        let summary = summary_line(m);
        let short = if cost(&full) < cost(&summary) {
            full.clone()
        } else {
            summary
        };
        if let Some(left) = room.checked_sub(cost(&short)) {
            room = left;
            listed.push((m, short, full));
        }
    }

    let mut names = Vec::new();
    let mut lines = Vec::new();
    let mut summaries = Vec::new();
    for (m, short, full) in listed {
        names.push(m.name.clone());
        match (room + cost(&short)).checked_sub(cost(&full)) {
            Some(left) if lines.len() < cfg.max_in_prompt => {
                room = left;
                lines.push(full);
            }
            _ => summaries.push(short),
        }
    }
    if !summaries.is_empty() {
        lines.push(SUMMARIES_HEADER.to_string());
        lines.append(&mut summaries);
    }
    Selection { lines, names }
}

pub(super) fn full_line(m: &LoadedSkill) -> String {
    let content = &m.manifest.content;
    let body = content.note.as_deref().unwrap_or(&content.r#abstract);
    format!("- {}: {}", m.name, body.trim())
}

fn summary_line(m: &LoadedSkill) -> String {
    let words: Vec<&str> = m.manifest.content.r#abstract.split_whitespace().collect();
    let mut summary = words.join(" ");
    if let Some((end, _)) = summary.char_indices().nth(SUMMARY_MAX_CHARS) {
        summary.truncate(end);
        summary.push('…');
    }
    format!("- {}: {summary}", m.name)
}

/// Characters a line takes in the prompt, its line break included. Not bytes:
/// a Chinese character is three.
fn cost(line: &str) -> usize {
    line.chars().count() + 1
}
