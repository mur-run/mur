// mur-research-gateway/src/thin.rs
//
// A rendered page with almost no text is usually not the page: a bot check, a
// block notice, or a shell whose script never ran. Returned as a success, a
// worker would cite it as content.

use crate::fetcher::{FetchError, FetchResult};

/// Fewest letters and digits a rendered page must have to count as content.
/// Measured 2026-12: bot-check and block pages had under 150 characters in
/// total, the shortest real page (example.com) over 700.
pub(crate) const MIN_CONTENT_CHARS: usize = 200;

/// Longest excerpt of a rejected page quoted in the error.
const MAX_EXCERPT_CHARS: usize = 400;

/// Turn a rendered page with too little text into an `Http` failure, so the
/// caller escalates or reports it like any other failed render. The text is
/// quoted in the error: a page that really is this short is not lost.
pub fn reject_thin(result: Result<FetchResult, FetchError>) -> Result<FetchResult, FetchError> {
    let page = result?;
    let visible = visible_text(&page.text);
    let count = visible.chars().filter(|c| c.is_alphanumeric()).count();
    if count >= MIN_CONTENT_CHARS {
        return Ok(page);
    }
    if count == 0 {
        return Err(FetchError::Http("the page rendered no text".into()));
    }
    let words: Vec<&str> = visible.split_whitespace().collect();
    let excerpt: String = words.join(" ").chars().take(MAX_EXCERPT_CHARS).collect();
    Err(FetchError::Http(format!(
        "the page rendered almost no text, which usually means a bot check or a \
         block page. All it said was: \"{excerpt}\""
    )))
}

/// Markdown with images and link targets removed, so a lone link with a long
/// URL, or an inline `data:` image, does not count as text.
fn visible_text(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut rest = markdown;
    while let Some(at) = rest.find("](") {
        let (label, target) = (&rest[..at], &rest[at + 2..]);
        let Some(end) = target.find(')') else {
            break;
        };
        match label.rfind('[') {
            Some(open) if label[..open].ends_with('!') => out.push_str(&label[..open - 1]),
            _ => out.push_str(label),
        }
        out.push(' ');
        rest = &target[end + 1..];
    }
    out.push_str(rest);
    out.replace('[', "")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(text: &str) -> Result<FetchResult, FetchError> {
        Ok(FetchResult {
            url: "https://example.com/".into(),
            status: 200,
            title: None,
            text: text.into(),
            tier: 2,
        })
    }

    fn reason(text: &str) -> String {
        match reject_thin(page(text)) {
            Err(FetchError::Http(m)) => m,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_bot_check_page_is_a_failure_that_quotes_what_it_said() {
        // What Lightpanda returned for a PubMed page behind a bot check.
        let m = reason(
            "[HHS Vulnerability Disclosure](https://www.hhs.gov/vulnerability-disclosure-policy/index.html)",
        );
        assert!(m.contains("\"HHS Vulnerability Disclosure\""), "{m}");
    }

    #[test]
    fn a_block_page_is_a_failure() {
        reason(
            "# Error 403 Forbidden\n\nForbidden\n\n### Error 54113\n\n---\n\nVarnish cache server",
        );
    }

    #[test]
    fn an_empty_page_says_so() {
        assert_eq!(reason(" \n "), "the page rendered no text");
    }

    #[test]
    fn long_urls_and_inline_images_are_not_content() {
        let long = "a".repeat(MIN_CONTENT_CHARS * 2);
        reason(&format!("[link](https://example.com/{long})"));
        reason(&format!("![logo](data:image/svg+xml;base64,{long})"));
    }

    #[test]
    fn a_page_at_the_minimum_is_kept_whole() {
        for letter in ["a", "字"] {
            let text = format!("[x](u) {}", letter.repeat(MIN_CONTENT_CHARS - 1));
            assert_eq!(reject_thin(page(&text)).unwrap().text, text);
        }
    }

    #[test]
    fn other_failures_pass_through() {
        assert!(matches!(
            reject_thin(Err(FetchError::TooLarge)),
            Err(FetchError::TooLarge)
        ));
    }
}
