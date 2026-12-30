// mur-research-gateway/src/fetcher/paging.rs
//
// Paging for `fetch`: a long document is returned in pages of at most
// `max_fetch_chars` characters, addressed by a character offset
// (`start_index`). Pages are cut from one cached copy (see `cache.rs`), and
// every page carries the document's digest so a caller can tell when two
// pages came from different copies.

use sha2::{Digest, Sha256};

/// Hex characters of the SHA-256 kept in `content_digest` — enough to tell
/// two versions of one page apart, short enough to cost the model nothing.
const DIGEST_HEX_CHARS: usize = 16;

/// One page of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    /// The page's characters, exactly — no marker (see [`Page::render`]).
    pub text: String,
    /// Characters in the WHOLE document, not this page.
    pub total_chars: usize,
    /// Offset of the next page; `None` on the last page.
    pub next_start_index: Option<usize>,
}

impl Page {
    /// The text the worker sees: the page, plus a marker naming how to read
    /// on when there is more.
    pub fn render(&self) -> String {
        match self.next_start_index {
            None => self.text.clone(),
            Some(next) => format!(
                "{}\n…[truncated: {} more chars — call fetch again with start_index={next}]",
                self.text,
                self.total_chars - next
            ),
        }
    }
}

/// Marker prepended when the caller's `expect_digest` no longer matches.
pub const CONTENT_CHANGED_MARKER: &str =
    "…[content changed since previous page — restart from start_index=0]";

/// Cut the page of `text` starting at character `start`, at most `max`
/// characters long, on codepoint boundaries. `max == 0` disables paging (the
/// rest of the document from `start`). A `start` past the end is an empty
/// last page, not an error.
pub fn page(text: &str, start: usize, max: usize) -> Page {
    let total_chars = text.chars().count();
    let begin = byte_at(text, start);
    let (end, next_start_index) = match max {
        0 => (text.len(), None),
        _ => {
            let stop = start.saturating_add(max);
            if stop >= total_chars {
                (text.len(), None)
            } else {
                (byte_at(text, stop), Some(stop))
            }
        }
    };
    Page {
        text: text[begin..end].to_string(),
        total_chars,
        next_start_index,
    }
}

/// Byte offset of the `n`-th character, or `text.len()` past the end.
fn byte_at(text: &str, n: usize) -> usize {
    text.char_indices().nth(n).map_or(text.len(), |(b, _)| b)
}

/// Short SHA-256 of the whole document, so pages from different copies are
/// detectable.
pub fn content_digest(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()[..DIGEST_HEX_CHARS]
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_pages(text: &str, max: usize) -> Vec<Page> {
        let mut out = vec![page(text, 0, max)];
        while let Some(next) = out.last().unwrap().next_start_index {
            out.push(page(text, next, max));
        }
        out
    }

    #[test]
    fn pages_concatenate_to_the_original() {
        for text in [
            "plain ascii text here",
            "繁體中文的長頁面內容測試",
            "a😀b😀c😀d😀e",
        ] {
            for max in 1..6 {
                let pages = all_pages(text, max);
                let joined: String = pages.iter().map(|p| p.text.as_str()).collect();
                assert_eq!(joined, text, "max={max}");
                assert!(pages.iter().all(|p| p.total_chars == text.chars().count()));
                assert!(pages.iter().all(|p| p.text.chars().count() <= max));
            }
        }
    }

    #[test]
    fn last_page_has_no_next_and_no_marker() {
        let p = page("hello world", 6, 100);
        assert_eq!(p.text, "world");
        assert_eq!(p.next_start_index, None);
        assert_eq!(p.render(), "world");
    }

    #[test]
    fn marker_names_the_next_offset_and_remaining_chars() {
        let p = page("0123456789", 0, 4);
        assert_eq!(p.next_start_index, Some(4));
        assert!(
            p.render()
                .ends_with("[truncated: 6 more chars — call fetch again with start_index=4]")
        );
    }

    #[test]
    fn start_past_end_is_an_empty_last_page() {
        let p = page("abc", 10, 2);
        assert_eq!(p.text, "");
        assert_eq!(p.next_start_index, None);
        assert_eq!(p.total_chars, 3);
    }

    #[test]
    fn zero_max_disables_paging() {
        let big = "x".repeat(10_000);
        assert_eq!(page(&big, 0, 0).text, big);
        assert_eq!(page(&big, 9_000, 0).text.len(), 1_000);
        assert_eq!(page(&big, 0, 0).next_start_index, None);
    }

    #[test]
    fn digest_is_short_stable_and_content_sensitive() {
        let d = content_digest("page v1");
        assert_eq!(d.len(), DIGEST_HEX_CHARS);
        assert_eq!(d, content_digest("page v1"));
        assert_ne!(d, content_digest("page v2"));
    }
}
