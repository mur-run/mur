use std::sync::OnceLock;

use crate::types::CompressError;
use tiktoken_rs::{CoreBPE, ENDOFPROMPT, ENDOFTEXT, FIM_MIDDLE, FIM_PREFIX, FIM_SUFFIX};

pub trait TokenCounter: Send + Sync {
    fn count(&self, text: &str) -> usize;
}

/// The cl100k tables, built on first use, shared by every counter in the
/// process and kept until it exits. Building them costs tens of milliseconds
/// and about 30 MB, and the compress hook makes a counter for each result it
/// looks at. An error is kept too: the tables are compiled into the binary, so
/// a second try would fail the same way.
static CL100K: OnceLock<Result<CoreBPE, String>> = OnceLock::new();

pub struct TiktokenCounter {
    bpe: &'static CoreBPE,
}

impl TiktokenCounter {
    pub fn new() -> Result<Self, CompressError> {
        CL100K
            .get_or_init(|| tiktoken_rs::cl100k_base().map_err(|e| e.to_string()))
            .as_ref()
            .map(|bpe| Self { bpe })
            .map_err(|e| CompressError::Tokenizer(e.clone()))
    }
}

/// Longest slice handed to tiktoken in one call.
///
/// cl100k matches a run of letters or whitespace as a single piece, and BPE on
/// one piece is quadratic: a 64 KiB run of `x` takes ~10 s (debug build), and a 2 MiB run
/// overflows fancy-regex's backtrack stack, which tiktoken unwraps into a
/// panic. Bounding every slice bounds every piece, so the worst case is linear
/// in the input. 256 B keeps a pathological slice well under a millisecond.
const MAX_ENCODE_BYTES: usize = 256;

/// Special tokens `cl100k_base` registers. `encode_with_special_tokens` counts
/// each as one token, but only when it lands whole inside one slice, so a hard
/// cut must never split one.
const CL100K_SPECIAL_TOKENS: [&str; 5] =
    [ENDOFTEXT, FIM_PREFIX, FIM_MIDDLE, FIM_SUFFIX, ENDOFPROMPT];

impl TokenCounter for TiktokenCounter {
    fn count(&self, text: &str) -> usize {
        encode_slices(text, MAX_ENCODE_BYTES, &CL100K_SPECIAL_TOKENS)
            .map(|s| self.bpe.encode_with_special_tokens(s).len())
            .sum()
    }
}

/// Splits `text` into slices of at most `max` bytes (or one char / one special
/// token, if that is wider). Each cut lands just before the last space in the
/// window that follows a non-whitespace char: cl100k starts a ` word` piece
/// there anyway, so ordinary prose counts the same as unsplit. Other
/// whitespace is not a safe cut (`.\n` is one piece). A window with no such
/// space is cut hard, and a hard cut can change the count, since tiktoken
/// would have merged across it.
/// A hard cut that would split one of `specials` moves to just before it (or
/// just after, if it starts the slice), so every special token is still
/// counted as exactly one token. Space cuts never split one: none contains a
/// space.
fn encode_slices<'a>(
    text: &'a str,
    max: usize,
    specials: &'a [&'a str],
) -> impl Iterator<Item = &'a str> + 'a {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        if rest.len() <= max {
            return Some(std::mem::take(&mut rest));
        }
        let mut window = max;
        while !rest.is_char_boundary(window) {
            window -= 1;
        }
        if window == 0 {
            window = rest.chars().next().map_or(rest.len(), char::len_utf8);
        }
        let cut = rest[..window]
            .rmatch_indices(' ')
            .map(|(i, _)| i)
            .find(|&i| {
                rest[..i]
                    .chars()
                    .next_back()
                    .is_some_and(|c| !c.is_whitespace())
            })
            .unwrap_or_else(|| avoid_special_split(rest, window, specials));
        let (head, tail) = rest.split_at(cut);
        rest = tail;
        Some(head)
    })
}

/// Returns `cut`, or a nearby cut that does not fall strictly inside an
/// occurrence of any of `specials` in `text`. `cut` must be a char boundary
/// greater than zero; the result is too.
///
/// Assumes no two of `specials` can overlap in text (true of cl100k's five):
/// it moves the cut out of the first special it finds and never rechecks the
/// new cut against the others.
fn avoid_special_split(text: &str, cut: usize, specials: &[&str]) -> usize {
    for special in specials {
        // Widen the probe outward to char boundaries; narrowing it could drop
        // the special next to a multibyte char.
        let mut lo = cut.saturating_sub(special.len() - 1);
        while !text.is_char_boundary(lo) {
            lo -= 1;
        }
        let mut hi = (cut + special.len() - 1).min(text.len());
        while !text.is_char_boundary(hi) {
            hi += 1;
        }
        if let Some(start) = text[lo..hi]
            .match_indices(special)
            .map(|(i, _)| lo + i)
            .find(|&s| s < cut && s + special.len() > cut)
        {
            return if start > 0 { start } else { special.len() };
        }
    }
    cut
}

pub struct HeuristicCounter;

impl TokenCounter for HeuristicCounter {
    fn count(&self, text: &str) -> usize {
        text.len().div_ceil(4)
    }
}

/// Returns best counter; never fails.
pub fn default_counter() -> Box<dyn TokenCounter> {
    match TiktokenCounter::new() {
        Ok(c) => Box::new(c),
        Err(_) => Box::new(HeuristicCounter),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiktoken_counts_are_positive_and_subword() {
        let c = TiktokenCounter::new().expect("cl100k_base loads");
        // tiktoken may tokenize "hello world" as 2 tokens; allow >=2 for vocab flexibility
        assert!(c.count("hello world") >= 2);
    }

    /// Every counter reads the same tables: rebuilding them for each result was
    /// a large fixed cost of the compress hook.
    #[test]
    fn counters_share_one_set_of_tables() {
        let a = TiktokenCounter::new().expect("cl100k_base loads");
        let b = std::thread::spawn(|| TiktokenCounter::new().expect("cl100k_base loads"))
            .join()
            .unwrap();
        assert!(std::ptr::eq(a.bpe, b.bpe));
    }

    /// Regression: a long run of one character class used to overflow
    /// fancy-regex's backtrack stack inside tiktoken, which unwraps the
    /// error and panics the runtime worker mid-turn.
    #[test]
    fn tiktoken_survives_long_single_class_runs() {
        let c = TiktokenCounter::new().expect("cl100k_base loads");
        for run in ["x", " "] {
            let text = run.repeat(2 * 1024 * 1024);
            assert!(c.count(&text) > 0, "run of {run:?} counted");
        }
    }

    #[test]
    fn slicing_leaves_prose_counts_unchanged() {
        let c = TiktokenCounter::new().expect("cl100k_base loads");
        let prose =
            "The quick brown fox jumps over the lazy dog.\n  Indented, then\ttab.\n\n".repeat(120);
        assert!(prose.len() > 4 * MAX_ENCODE_BYTES);
        let unsplit = c.bpe.encode_with_special_tokens(&prose).len();
        assert_eq!(c.count(&prose), unsplit);
    }

    #[test]
    fn slices_cover_input_within_bound_on_char_boundaries() {
        let text = format!("{}é漢字 tail{}", "x".repeat(3000), " y".repeat(900));
        let slices: Vec<&str> = encode_slices(&text, 7, &CL100K_SPECIAL_TOKENS).collect();
        assert_eq!(slices.concat(), text);
        assert!(slices.iter().all(|s| s.len() <= 7));
        // A window narrower than one char still makes progress.
        assert_eq!(
            encode_slices("漢字", 1, &CL100K_SPECIAL_TOKENS).collect::<Vec<_>>(),
            ["漢", "字"]
        );
    }

    #[test]
    fn edge_inputs_count_and_slice_sanely() {
        let c = TiktokenCounter::new().expect("cl100k_base loads");
        assert_eq!(c.count(""), 0);
        assert_eq!(encode_slices("", 8, &CL100K_SPECIAL_TOKENS).count(), 0);
        // max == 0 degrades to one char per slice instead of looping.
        assert_eq!(
            encode_slices("a漢", 0, &CL100K_SPECIAL_TOKENS).collect::<Vec<_>>(),
            ["a", "漢"]
        );
        // Four-byte chars never split mid-codepoint.
        let emoji = "🐦".repeat(300);
        let slices: Vec<&str> = encode_slices(&emoji, 6, &CL100K_SPECIAL_TOKENS).collect();
        assert_eq!(slices.concat(), emoji);
        assert!(slices.iter().all(|s| s.len() == 4));
        assert!(c.count(&emoji) > 0);
    }

    /// Regression: a hard cut straddling a special token such as
    /// `<|endoftext|>` used to encode it as several ordinary tokens, and the
    /// error grew with every occurrence. Covers all five cl100k specials.
    #[test]
    fn hard_cuts_never_split_special_tokens() {
        let c = TiktokenCounter::new().expect("cl100k_base loads");
        for special in CL100K_SPECIAL_TOKENS {
            let ids = c.bpe.encode_with_special_tokens(special);
            assert_eq!(ids.len(), 1, "{special} is one token");
            // Every offset puts some occurrence across a hard-cut boundary.
            for pad in 0..special.len() {
                let unit = format!("{}{special}", "x".repeat(MAX_ENCODE_BYTES - pad));
                let text = unit.repeat(40);
                let slices: Vec<&str> =
                    encode_slices(&text, MAX_ENCODE_BYTES, &CL100K_SPECIAL_TOKENS).collect();
                assert_eq!(slices.concat(), text);
                let whole: usize = slices.iter().map(|s| s.matches(special).count()).sum();
                assert_eq!(whole, 40, "pad {pad}: a slice split {special}");
                let special_ids: usize = slices
                    .iter()
                    .flat_map(|s| c.bpe.encode_with_special_tokens(s))
                    .filter(|&t| t == ids[0])
                    .count();
                assert_eq!(special_ids, 40, "pad {pad}: {special}");
            }
            // A special token wider than the window still comes out whole.
            let short = format!("{special}ab");
            let tight: Vec<&str> = encode_slices(&short, 4, &CL100K_SPECIAL_TOKENS).collect();
            assert_eq!(tight, [special, "ab"]);
            // Multibyte chars around the special must not hide it from the
            // probe; some pad puts the probe's low end inside `é`.
            for pad in 0..=special.len() {
                let text = format!("{}é{special}漢{}", "x".repeat(64 - pad), "y".repeat(64));
                let slices: Vec<&str> = encode_slices(&text, 64, &CL100K_SPECIAL_TOKENS).collect();
                assert_eq!(slices.concat(), text);
                let whole: usize = slices.iter().map(|s| s.matches(special).count()).sum();
                assert_eq!(whole, 1, "pad {pad}: a slice split {special}");
            }
        }
    }

    #[test]
    fn heuristic_is_chars_over_four() {
        let h = HeuristicCounter;
        assert_eq!(h.count("abcd"), 1);
        assert_eq!(h.count("abcde"), 2);
    }
}
