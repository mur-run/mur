//! Diff compressor. Reformat+Offload: keep headers and changed (+/-) lines;
//! collapse long unchanged-context runs (>3 lines) to a marker; stash full diff.
//! Output printed around the diff keeps the lines that say how it ended.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

use crate::ccr::CcrStore;
use crate::tokenizer::TokenCounter;
use crate::types::{CompressCtx, CompressError, CompressOutput, ContentType};
use crate::verdict;

const CONTEXT_KEEP: usize = 3;

/// `@@ -1,20 +1,21 @@`; a missing count means 1.
static HUNK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^@@ -\d+(?:,(\d+))? \+\d+(?:,(\d+))? @@").unwrap());

/// Old and new line counts a hunk header announces; `(0, 0)` for other lines.
fn hunk_size(line: &str) -> (usize, usize) {
    if line.starts_with("@@@") {
        // Merge diff, counted differently: run to the first line that cannot
        // be hunk content.
        return (usize::MAX, usize::MAX);
    }
    HUNK.captures(line).map_or((0, 0), |c| {
        let count = |g| c.get(g).map_or(1, |m| m.as_str().parse().unwrap_or(0));
        (count(1), count(2))
    })
}

/// Which lines are hunk content, by the line counts in each hunk header.
/// Indentation alone cannot tell: test runners indent their verdicts too.
fn hunk_lines(lines: &[&str]) -> Vec<bool> {
    let (mut old, mut new) = (0usize, 0usize);
    lines
        .iter()
        .map(|l| {
            let first = l.chars().next();
            // A hunk can be cut short, so also stop at any other first char.
            let inside =
                (old, new) != (0, 0) && matches!(first, None | Some(' ' | '+' | '-' | '\\'));
            if !inside {
                (old, new) = hunk_size(l);
                return false;
            }
            // Some tools strip the space from a blank context line.
            if matches!(first, None | Some(' ' | '-')) {
                old = old.saturating_sub(1);
            }
            if matches!(first, None | Some(' ' | '+')) {
                new = new.saturating_sub(1);
            }
            true
        })
        .collect()
}

fn is_header(l: &str) -> bool {
    l.starts_with("diff ")
        || l.starts_with("@@")
        || l.starts_with("--- ")
        || l.starts_with("+++ ")
        || l.starts_with("index ")
}

pub fn compress(
    content: &str,
    _ctx: &CompressCtx,
    store: &CcrStore,
    tok: &dyn TokenCounter,
) -> Result<CompressOutput, CompressError> {
    let lines: Vec<&str> = content.lines().collect();
    let mut transforms = vec!["diff.trim_context".to_string()];
    let mut kept: Vec<String> = Vec::new();
    let mut context_run = 0usize;
    let mut dropped = 0usize;

    // Only lines outside the hunks can carry the command's verdict; inside,
    // a failure is just source text.
    let in_hunk = hunk_lines(&lines);
    let outside: Vec<usize> = (0..lines.len()).filter(|&i| !in_hunk[i]).collect();
    let candidates: Vec<&str> = outside.iter().map(|&i| lines[i]).collect();
    let verdict = verdict::find(&candidates);
    let rescued: BTreeSet<usize> = verdict.keep.iter().map(|&c| outside[c]).collect();
    let mut shown = vec![false; lines.len()];

    for (i, l) in lines.iter().enumerate() {
        let change = l.starts_with('+') || l.starts_with('-');
        let header = is_header(l);
        let context = !change && !header && !rescued.contains(&i);
        if context {
            context_run += 1;
            if context_run <= CONTEXT_KEEP {
                kept.push((*l).to_string());
                shown[i] = true;
            } else {
                dropped += 1;
            }
        } else {
            if context_run > CONTEXT_KEEP {
                kept.push(format!(
                    "... ({} unchanged lines)",
                    context_run - CONTEXT_KEEP
                ));
            }
            context_run = 0;
            kept.push((*l).to_string());
            shown[i] = true;
        }
    }
    if context_run > CONTEXT_KEEP {
        kept.push(format!(
            "... ({} unchanged lines)",
            context_run - CONTEXT_KEEP
        ));
    }

    if dropped == 0 {
        return Ok(CompressOutput {
            compressed: content.to_string(),
            hash: None,
            transforms,
        });
    }

    let items: Vec<String> = lines.iter().map(|s| s.to_string()).collect();
    let hash = store
        .put_original(content, items, ContentType::GitDiff, tok)
        .map_err(|e| CompressError::Store(e.to_string()))?;
    transforms.push("diff.offload".to_string());

    if let Some(note) = verdict.omitted_note(|c| shown[outside[c]]) {
        kept.push(note);
    }
    let mut body = kept.join("\n");
    body.push_str(&format!(
        "\n[diff context trimmed; {dropped} lines offloaded. Full diff: hash={hash}]"
    ));
    Ok(CompressOutput {
        compressed: body,
        hash: Some(hash),
        transforms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CompressConfig;
    use crate::tokenizer::HeuristicCounter;

    #[test]
    fn trims_large_unchanged_context() {
        let cfg = CompressConfig::default();
        let dir = tempfile::tempdir().unwrap();
        let store = CcrStore::new(dir.path(), 3600, 100, 1 << 30, false).unwrap();
        let ctx = CompressCtx {
            query: None,
            config: &cfg,
        };
        let mut s = String::from("diff --git a/x b/x\n@@ -1,20 +1,20 @@\n");
        for _ in 0..20 {
            s.push_str(" unchanged\n");
        }
        s.push_str("+added line\n");
        let out = compress(&s, &ctx, &store, &HeuristicCounter).unwrap();
        assert!(out.compressed.contains("+added line"));
        assert!(out.compressed.contains("unchanged lines)"));
        assert!(out.hash.is_some());
    }
}
