//! Diff compressor. Reformat+Offload: keep every changed line; collapse long
//! runs of unchanged context to a marker; shorten output printed around the
//! diff the way the generic fallback does; stash the original. Only lines that
//! [`crate::hunk`] places inside a hunk are ever called unchanged.

use std::collections::BTreeSet;

use crate::ccr::CcrStore;
use crate::hunk::{self, Kind};
use crate::tokenizer::TokenCounter;
use crate::types::{CompressCtx, CompressError, CompressOutput, ContentType};
use crate::verdict;

const CONTEXT_KEEP: usize = 3;

pub fn compress(
    content: &str,
    ctx: &CompressCtx,
    store: &CcrStore,
    tok: &dyn TokenCounter,
) -> Result<CompressOutput, CompressError> {
    let lines: Vec<&str> = content.lines().collect();
    let mut transforms = vec!["diff.trim_context".to_string()];
    let kinds = hunk::classify(&lines);

    // Only text can say how the command ended; a changed line that mentions a
    // failure is kept anyway and must not use up the rescue budget.
    let text: Vec<usize> = (0..lines.len())
        .filter(|i| matches!(kinds[*i], Kind::Text | Kind::Unsure))
        .collect();
    let text_lines: Vec<&str> = text.iter().map(|i| lines[*i]).collect();
    let verdict = verdict::find_in_parts(&text_lines, |i| kinds[text[i]] == Kind::Unsure);
    let rescued: BTreeSet<usize> = verdict.keep.iter().map(|i| text[*i]).collect();

    let mut kept: Vec<String> = Vec::new();
    let mut shown = vec![false; lines.len()];
    let mut dropped = 0usize;
    let mut start = 0;
    let shown_as = |kind: &Kind| match kind {
        Kind::Unsure => Kind::Text,
        other => *other,
    };
    for run in kinds.chunk_by(|a, b| shown_as(a) == shown_as(b)) {
        let end = start + run.len();
        let label = match run[0] {
            Kind::Context => "unchanged lines",
            _ => "lines omitted",
        };
        let mut hidden = 0;
        for (i, line) in lines.iter().enumerate().take(end).skip(start) {
            let keep = match run[0] {
                Kind::Header | Kind::Change => true,
                Kind::Context => i < start + CONTEXT_KEEP,
                Kind::Unsure | Kind::Text => {
                    i < start + ctx.config.protect_head_lines
                        || i + ctx.config.protect_tail_lines >= end
                        || rescued.contains(&i)
                        // All that names a binary or renamed file.
                        || hunk::is_file_header(&verdict::strip_ansi(line))
                }
            };
            if !keep {
                hidden += 1;
                continue;
            }
            if hidden > 0 {
                kept.push(format!("... ({hidden} {label})"));
                dropped += hidden;
                hidden = 0;
            }
            kept.push(line.to_string());
            shown[i] = true;
        }
        if hidden > 0 {
            kept.push(format!("... ({hidden} {label})"));
            dropped += hidden;
        }
        start = end;
    }

    if dropped == 0 {
        return Ok(CompressOutput {
            compressed: content.to_string(),
            hash: None,
            transforms,
        });
    }
    kept.extend(verdict.omitted_note(|i| shown[text[i]]));

    let items: Vec<String> = lines.iter().map(|s| s.to_string()).collect();
    let hash = store
        .put_original(content, items, ContentType::GitDiff, tok)
        .map_err(|e| CompressError::Store(e.to_string()))?;
    transforms.push("diff.offload".to_string());

    let mut body = kept.join("\n");
    body.push_str(&format!(
        "\n[diff shortened; {dropped} lines offloaded. Full output: hash={hash}]"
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
        let mut s = String::from("diff --git a/x b/x\n@@ -1,20 +1,21 @@\n");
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
