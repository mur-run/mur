//! Generic fallback: densify (trim trailing ws, collapse blank runs), offload
//! the original to the CCR store, and return a preview — head, tail, and the
//! lines that say how the command ended ([`crate::verdict`]) — so the model can
//! retrieve the full content when it needs it. Falls back to densify-only on
//! store failure.

use crate::ccr::CcrStore;
use crate::tokenizer::TokenCounter;
use crate::types::{CompressCtx, CompressError, CompressOutput, ContentType};
use crate::verdict;

/// Outputs this short are shown whole; clipping their lines would hide most of
/// the content.
const MAX_WHOLE_LINES: usize = 3;

pub fn compress(
    content: &str,
    ctx: &CompressCtx,
    store: &CcrStore,
    tok: &dyn TokenCounter,
) -> Result<CompressOutput, CompressError> {
    // Densify in place (same as before).
    let mut densified = String::with_capacity(content.len());
    let mut blank_run = 0;
    for line in content.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
        } else {
            blank_run = 0;
        }
        densified.push_str(trimmed);
        densified.push('\n');
    }
    if !content.ends_with('\n') {
        densified.pop();
    }

    // Offload the ORIGINAL (untrimmed) so retrieval is lossless.
    let items: Vec<String> = content.lines().map(|s| s.to_string()).collect();
    let hash = match store.put_original(content, items, ContentType::Generic, tok) {
        Ok(h) => h,
        Err(_) => {
            // Store write failed — fall back to densify-only.
            return Ok(CompressOutput {
                compressed: densified,
                hash: None,
                transforms: vec!["fallback.whitespace".into()],
            });
        }
    };

    let lines: Vec<&str> = densified.lines().filter(|l| !l.trim().is_empty()).collect();
    let n = lines.len();
    let verdict = verdict::find(&lines);
    let is_shown = |i: usize| {
        i < ctx.config.protect_head_lines
            || i >= n.saturating_sub(ctx.config.protect_tail_lines)
            || verdict.keep.contains(&i)
    };
    let mut out = String::new();
    let mut shown = 0;
    let mut next = 0;
    for (i, line) in lines.iter().enumerate() {
        if !is_shown(i) {
            continue;
        }
        if i > next {
            out.push_str(&format!("[... {} lines ...]\n", i - next));
        }
        if n <= MAX_WHOLE_LINES {
            out.push_str(line);
        } else {
            out.push_str(&verdict::clip(line));
        }
        out.push('\n');
        shown += 1;
        next = i + 1;
    }
    if let Some(note) = verdict.omitted_note(is_shown) {
        out.push_str(&note);
        out.push('\n');
    }
    let token_count = tok.count(&densified);
    let skipped = densified.lines().count().saturating_sub(shown);

    out.push_str(&format!(
        "[... {} lines, ~{} tokens archived. Retrieve: hash={}]",
        skipped, token_count, hash
    ));

    Ok(CompressOutput {
        compressed: out,
        hash: Some(hash),
        transforms: vec!["fallback.offload".into()],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CompressConfig;
    use crate::tokenizer::HeuristicCounter;

    #[test]
    fn offloads_and_shows_preview() {
        let cfg = CompressConfig::default();
        let dir = tempfile::tempdir().unwrap();
        let store = CcrStore::new(dir.path(), 3600, 10, 1 << 30, false).unwrap();
        let ctx = CompressCtx {
            query: None,
            config: &cfg,
        };
        let input = "line one   \n\n\n\nline two\n\n\n\nline three\nline four\n";
        let out = compress(input, &ctx, &store, &HeuristicCounter).unwrap();
        // Short enough that every line is in the head window.
        assert!(out.compressed.contains("line one"));
        assert!(out.compressed.contains("line two"));
        assert!(out.compressed.contains("line three"));
        // Marker present + offloaded
        assert!(out.compressed.contains("archived. Retrieve: hash="));
        assert!(out.hash.is_some(), "generic must offload");
        // Full original retrievable
        let entry = store.get(out.hash.as_ref().unwrap()).unwrap().unwrap();
        assert_eq!(entry.original_text, input);
    }
}
