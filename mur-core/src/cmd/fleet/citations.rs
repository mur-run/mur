//! Does a report say where its numbered citations point?
//!
//! A report that cites `[1]` … `[15]` and never lists them reads as sourced
//! and cannot be checked. Observed 2026-12-28: a deep-research worker did
//! exactly that and the run was saved and recorded `converged`.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

/// Somewhere a reader can go: a URL, or a bare `host.tld/path`.
const LOCATION: &str = r"(?:https?://|\b(?:[A-Za-z0-9-]+\.)+[A-Za-z]{2,}/)[^\s|]";

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static pattern")
}

/// `[1]`, `[^1]`, `[1, 2]`, `[4-6]`. Three digits at most, so `[2024]` is a year.
static CITATION: LazyLock<Regex> =
    LazyLock::new(|| re(r"\[\^?(\d{1,3}(?:\s*[,–-]\s*\^?\d{1,3})*)\]"));
/// A location right after its number: `[1](url)`, `[1]: <url>`, `[1] url`.
static INLINE_SOURCE: LazyLock<Regex> =
    LazyLock::new(|| re(&format!(r"\[\^?(\d{{1,3}})\][\s:(<*]*{LOCATION}")));
/// A line that opens a source entry: `[1] …`, `- [1] …`, `1. …`, `| [1] | …`.
static ENTRY: LazyLock<Regex> =
    LazyLock::new(|| re(r"^[\s>*_|+-]*(?:\[\^?(\d{1,3})\]|(\d{1,3})[.)]\s)"));
static HAS_LOCATION: LazyLock<Regex> = LazyLock::new(|| re(LOCATION));
static INLINE_CODE: LazyLock<Regex> = LazyLock::new(|| re(r"`[^`\n]*`"));

/// The citation numbers `text` uses without giving a location for them,
/// ascending. Empty when every number resolves, or when the text cites none.
pub(crate) fn missing_sources(text: &str) -> Vec<u32> {
    let text = without_code(text);
    let listed = listed_sources(&text);
    cited_numbers(&text)
        .into_iter()
        .filter(|n| !listed.contains(n))
        .collect()
}

/// `numbers` as they appear in a report: `[1], [2]`.
pub(crate) fn format_numbers(numbers: &[u32]) -> String {
    let shown: Vec<String> = numbers.iter().map(|n| format!("[{n}]")).collect();
    shown.join(", ")
}

/// `text` without fenced blocks and inline code, where `[1]` is an index.
fn without_code(text: &str) -> String {
    let mut fenced = false;
    let mut kept = String::new();
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        } else if !fenced {
            kept.push_str(&INLINE_CODE.replace_all(line, ""));
        }
        kept.push('\n');
    }
    kept
}

fn cited_numbers(text: &str) -> BTreeSet<u32> {
    let number = |s: &str| s.trim().trim_start_matches('^').parse::<u32>().ok();
    let mut cited = BTreeSet::new();
    for group in CITATION.captures_iter(text) {
        for part in group[1].split(',') {
            let mut ends = part.split(['-', '–']).filter_map(number);
            let Some(first) = ends.next() else { continue };
            cited.extend(first..=ends.next_back().unwrap_or(first));
        }
    }
    cited.remove(&0);
    cited
}

fn listed_sources(text: &str) -> BTreeSet<u32> {
    let mut listed: BTreeSet<u32> = INLINE_SOURCE
        .captures_iter(text)
        .filter_map(|c| c[1].parse().ok())
        .collect();
    // An entry runs until the next entry or a blank line.
    let mut entry: Option<u32> = None;
    for line in text.lines() {
        if line.trim().is_empty() {
            entry = None;
        } else if let Some(c) = ENTRY.captures(line) {
            entry = c.get(1).or(c.get(2)).and_then(|m| m.as_str().parse().ok());
        }
        if let Some(n) = entry
            && HAS_LOCATION.is_match(line)
        {
            listed.insert(n);
        }
    }
    listed
}

#[cfg(test)]
mod tests {
    use super::missing_sources;

    #[test]
    fn numbers_without_a_source_list_are_missing() {
        assert_eq!(
            missing_sources("Turso is a rewrite. [1][3] libSQL is a fork. [2]"),
            [1, 2, 3]
        );
        assert_eq!(
            missing_sources("Both are MIT [1, 2] and maintained [4-6]."),
            [1, 2, 4, 5, 6]
        );
    }

    #[test]
    fn a_source_list_resolves_its_numbers() {
        for list in [
            "[1] https://a.example/x\n[2] Title, https://b.example",
            "- [1] https://a.example\n- [2]: <https://b.example>",
            "1. https://a.example\n2. Title: https://b.example",
            "**[1]** A title\n  https://a.example\n**[2]** https://b.example",
            "| [1] | https://a.example |\n| [2] | https://b.example |",
        ] {
            let text = format!("Fact one. [1] Fact two. [2]\n\nSources:\n{list}\n");
            assert!(missing_sources(&text).is_empty(), "{list}");
        }
    }

    #[test]
    fn only_the_unlisted_number_is_missing() {
        let text = "One. [1] Two. [2]\n\nSources:\n[1] https://a.example\n[2] the vendor docs\n";
        assert_eq!(missing_sources(text), [2]);
        // The next entry's URL does not belong to the one before it.
        let text = "One. [1] Two. [2]\n\n[1] the vendor docs\n[2] https://b.example\n";
        assert_eq!(missing_sources(text), [1]);
    }

    #[test]
    fn one_line_lists_footnotes_and_bare_hosts_count() {
        for text in [
            "A [1] b [2]. Sources: [1] https://a.example [2] https://b.example",
            "A[^1].\n\n[^1]: https://a.example",
            "重寫[1]。\n\n來源：\n[1] docs.turso.tech/libsql",
        ] {
            assert!(missing_sources(text).is_empty(), "{text}");
        }
        assert_eq!(missing_sources("重寫[1]。"), [1]);
    }

    #[test]
    fn inline_links_and_uncited_text_need_no_list() {
        assert!(missing_sources("A fact ([docs](https://a.example)).").is_empty());
        assert!(missing_sources("A fact [1](https://a.example), again [1].").is_empty());
        assert!(missing_sources("No citations at all.").is_empty());
    }

    #[test]
    fn brackets_that_are_not_citations_are_ignored() {
        let text = "Use `argv[1]`.\n```c\nx = a[2];\n```\n- [ ] todo\nSince [2024] and [v3].";
        assert!(missing_sources(text).is_empty());
    }
}
