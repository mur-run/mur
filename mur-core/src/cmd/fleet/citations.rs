//! Does a report say where its numbered citations point?
//!
//! A report that cites `[1]` … `[15]` and never lists them reads as sourced
//! and cannot be checked. Observed 2026-12-28: a deep-research worker did
//! exactly that and the run was saved and recorded `converged`.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

/// Somewhere a reader can go: a URL, a bare `host.tld/path`, a DOI or an arXiv id.
const LOCATION: &str = r"(?:https?://|\b(?:[A-Za-z0-9-]+\.)+[A-Za-z]{2,}/|\b(?i:doi:?\s*)?10\.\d{4,9}/|\b(?i:arxiv:\s*)(?:\d{4}\.|[a-z.-]+/))[^\s|]";

/// What the brackets of a citation hold: `1`, `^1`, `1, 2`, `4-6`. Three
/// digits at most, so `[2024]` is a year.
const NUMBERS: &str = r"\^?\d{1,3}(?:\s*[,–-]\s*\^?\d{1,3})*";

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static pattern")
}

static CITATION: LazyLock<Regex> = LazyLock::new(|| re(&format!(r"\[({NUMBERS})\]")));

/// A unit right after the brackets: `[5, 12] ms` is a measured interval.
static UNIT: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^\s*(?:[%°]|(?:ns|[µμu]s|ms|s|sec|seconds|min|minutes|hours|days|[KMGT]i?B|bytes|[kMG]?bps|[kMG]?Hz|px|mm|cm|km|kg)\b)",
    )
});

/// A location right after its number: `[1](url)`, `[1]: <url>`, `[1-2] url`.
static INLINE_SOURCE: LazyLock<Regex> =
    LazyLock::new(|| re(&format!(r"\[({NUMBERS})\][\s:(<*`]*{LOCATION}")));

/// A line that opens a source entry: `[1] …`, `- [1-2] …`, `1. …`, `| [1] | …`.
static ENTRY: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"^[\s>*_|+-]*(?:\[({NUMBERS})\]|(\d{{1,3}})[.)]\s)"
    ))
});
/// A heading that opens a source entry: `### [1] …`. Not `## 1. …`, which is
/// how a report numbers its own sections.
static HEADING_ENTRY: LazyLock<Regex> =
    LazyLock::new(|| re(&format!(r"^\s*#{{1,6}}\s+[*_]*\[({NUMBERS})\]")));
/// Words for what a source list holds, and words for the list itself that can
/// follow them: `參考` and `連結`, `sources` and `consulted`.
const SOURCES_NOUN: &str = r"(?:\b(?:sources|references|(?:source|reference) (?:links?|list|urls?)|bibliography|citations|works (?:cited|consulted)|(?:quellen|literatur)(?:verzeichnis|angaben|nachweise?|liste)?|fuentes|fontes|referencias|referências|références)\b|(?:[資资]料)?[來来]源|[參参]考|文[獻献]|出[處处典]|引用元?|ソース|출처|참고)";
const LIST_NOUN: &str = r"(?:\w+ed\b|list|links?|urls?|(?:以下|下列)?(?:[資资][料源]|文[獻献章]|[論论]文|[書书][目籍]|[連链][結接]|[網网][址站頁页]|[清列][單单表]|一[覽览覧]|[說说]明|[彙汇]整|整理|如下|リンク|サイト)|자료|문헌|목록|링크)";
/// A title that names a source list: `## 4. 參考資料`, `**參考連結：**`. Only the
/// `1. …` form needs one, and only when more text follows the list, so an
/// unlisted language still works.
///
/// The words have to end the title or a part of it. Followed by anything else
/// they belong to another subject: `Weak references in Rust`, `參考架構`. Words
/// that mostly do, like `reference`, have to be the whole title.
static SOURCES_NAME: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?i)(?:{SOURCES_NOUN}(?:\s*{LIST_NOUN})*\s*(?:$|[^\w\s]|(?:and|und|y|et|e)\b|以及|[與与和及と및])|^[\W_]*(?:\d+[.)]\s*)?(?:source|reference|links?)[\W_]*$)"
    ))
});
/// The same as a line of its own: `Sources:`, `**來源**`.
static SOURCES_LABEL: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?i)^[\s>*_]*{SOURCES_NOUN}(?:\s*{LIST_NOUN})*[\s*_:：]*$"
    ))
});
/// Any line that stands as a title without being a heading: bold throughout,
/// or closed by its only colon.
static LABEL: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^[\s>*+-]*(?:(?:\*\*|__)[^*_]+(?:\*\*|__)[\s:：]*|[^\s:：][^:：]*[:：][\s*_]*)$")
});
static HEADING: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*(#{1,6})\s"));
/// A line that is itself a location: `<url>`, `- URL: url`, `[title](url)`.
static LOCATION_LINE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"^[\s>*_|+`<(-]*(?:[^\s:：]{{1,12}}[:：][\s*_`<(]*)?(?:\[[^\]]*\]\(<?)?{LOCATION}"
    ))
});
static HAS_LOCATION: LazyLock<Regex> = LazyLock::new(|| re(LOCATION));
static INLINE_CODE: LazyLock<Regex> = LazyLock::new(|| re(r"`[^`\n]*`"));

/// The citation numbers `text` uses without giving a location for them,
/// ascending. Empty when every number resolves, or when the text cites none.
pub(crate) fn missing_sources(text: &str) -> Vec<u32> {
    // Code hides citations (`argv[1]`) but not sources: a URL in backticks or
    // a source list in a fenced block is still somewhere to go.
    let listed = listed_sources(text);
    cited_numbers(&without_code(text))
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

/// The numbers a bracket group stands for: `4-6, 9` is 4, 5, 6 and 9.
fn expand(group: &str) -> BTreeSet<u32> {
    let number = |s: &str| s.trim().trim_start_matches('^').parse::<u32>().ok();
    let mut numbers = BTreeSet::new();
    for part in group.split(',') {
        let mut ends = part.split(['-', '–']).filter_map(number);
        let Some(first) = ends.next() else { continue };
        numbers.extend(first..=ends.next_back().unwrap_or(first));
    }
    numbers
}

/// `[0, 10]` (citations count from 1) or `[5, 12] ms`.
fn is_interval(group: &str, after: &str) -> bool {
    let ends: Vec<&str> = group.split([',', '-', '–']).map(str::trim).collect();
    ends.iter().any(|n| n.parse() == Ok(0u32)) || (ends.len() == 2 && UNIT.is_match(after))
}

fn cited_numbers(text: &str) -> BTreeSet<u32> {
    CITATION
        .captures_iter(text)
        .filter(|c| !is_interval(&c[1], &text[c.get(0).map_or(0, |m| m.end())..]))
        .flat_map(|c| expand(&c[1]))
        .collect()
}

/// A run's completion marker: one bare ASCII word on its own line.
fn is_sentinel(line: &str) -> bool {
    let word = line.trim();
    word.is_ascii() && !word.contains(char::is_whitespace)
}

/// Where a `1. …` line may be a source entry rather than numbered prose.
#[derive(Clone, Copy, PartialEq)]
enum Sources {
    /// Not under a title: only if the list turns out to close the text.
    Untitled,
    /// Under a `Sources:` line, until the next paragraph.
    Label,
    /// Under a `## Sources` heading of this level, until the next heading that
    /// is not below it.
    Heading(usize),
}

/// Is `line` the title of the source list `below` it? Right under an entry and
/// above a location it is a field of that entry instead: `**來源網址：**`.
fn titles_list(line: &str, after_blank: bool, below: &[&str]) -> bool {
    let next = below.iter().find(|l| !l.trim().is_empty()).unwrap_or(&"");
    if SOURCES_LABEL.is_match(line) {
        return after_blank || !LOCATION_LINE.is_match(next);
    }
    LABEL.is_match(line)
        && !ENTRY.is_match(line)
        && SOURCES_NAME.is_match(line)
        && ENTRY.captures(next).is_some_and(|c| c.get(2).is_some())
}

fn listed_sources(text: &str) -> BTreeSet<u32> {
    let mut listed: BTreeSet<u32> = INLINE_SOURCE
        .captures_iter(text)
        .flat_map(|c| expand(&c[1]))
        .collect();
    // An entry runs until the next entry or heading. Unless a heading opened
    // it, a blank line ends it too, except when a location follows the gap.
    let mut entry = BTreeSet::new();
    let mut under_heading = false;
    let mut after_blank = false;
    // `1. …` entries outside a titled list. Prose, a heading or a citation
    // further down shows they were body text, and drops them.
    let mut untitled: BTreeSet<u32> = BTreeSet::new();
    let mut entry_untitled = false;
    let mut sources = Sources::Untitled;
    let mut cited = false;
    let lines: Vec<&str> = text.lines().collect();
    for (i, &line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            after_blank = true;
            continue;
        }
        if let Some(c) = HEADING_ENTRY.captures(line) {
            entry = expand(&c[1]);
            entry_untitled = false;
            under_heading = true;
        } else if let Some(c) = HEADING.captures(line) {
            entry.clear();
            untitled.clear();
            let level = c[1].len();
            // Subheadings group a source list, they do not end it.
            if !matches!(sources, Sources::Heading(top) if level > top) {
                sources = if !SOURCES_NAME.is_match(line) {
                    Sources::Untitled
                } else if level == 1 && !cited {
                    // A `#` above every citation titles the report, not its
                    // sources, so it covers nothing past the next heading.
                    Sources::Heading(usize::MAX)
                } else {
                    Sources::Heading(level)
                };
            }
        } else if titles_list(line, after_blank, &lines[i + 1..]) {
            entry.clear();
            untitled.clear();
            if sources == Sources::Untitled {
                sources = Sources::Label;
            }
        } else if let Some(c) = ENTRY.captures(line) {
            let numbered = c.get(2).is_some();
            entry = c
                .get(1)
                .or(c.get(2))
                .map_or_else(BTreeSet::new, |m| expand(m.as_str()));
            entry_untitled = numbered && sources == Sources::Untitled;
            under_heading = false;
            // A numbered claim that cites something is not a source.
            if entry_untitled && CITATION.is_match(line) {
                entry.clear();
                untitled.clear();
            }
        } else {
            let paragraph = after_blank && !LOCATION_LINE.is_match(line) && !is_sentinel(line);
            if paragraph && !under_heading {
                entry.clear();
            }
            if paragraph && sources == Sources::Label {
                sources = Sources::Untitled;
            }
            // An indented line continues the entry above it.
            let continues = line.starts_with([' ', '\t']);
            if (paragraph && !continues) || CITATION.is_match(line) {
                untitled.clear();
            }
        }
        after_blank = false;
        cited |= CITATION.is_match(line);
        if HAS_LOCATION.is_match(line) {
            if entry_untitled {
                untitled.extend(&entry);
            } else {
                listed.extend(&entry);
            }
        }
    }
    listed.extend(untitled);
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
    fn a_source_in_code_still_resolves_its_number() {
        for list in [
            "[1] `https://a.example`",
            "[1] Title: `https://a.example/x`",
            "```\n[1] https://a.example\n```",
        ] {
            let text = format!("A fact. [1]\n\nSources:\n{list}\n");
            assert!(missing_sources(&text).is_empty(), "{list}");
        }
    }

    #[test]
    fn a_source_below_its_title_resolves_its_number() {
        for list in [
            "### [1] A title\nhttps://a.example",
            "### [1] A title\n\n- Author: someone\n- URL: https://a.example",
            "[1] A title\n\nhttps://a.example",
            "[1] A title\n\n  **URL:** <https://a.example>",
            "[1] 標題\n\n網址：`https://a.example`",
            "[1] A title\n\n[the page](https://a.example)",
            "[1] 標題\n**來源網址：**\nhttps://a.example",
            "[1] 標題\n來源：\nhttps://a.example",
        ] {
            let text = format!("A fact. [1]\n\nSources:\n\n{list}\n");
            assert!(missing_sources(&text).is_empty(), "{list}");
        }
    }

    #[test]
    fn a_url_outside_the_entry_does_not_resolve_it() {
        for text in [
            // Prose after the gap, not the entry's own location.
            "[1] says so.\n\nThe vendor also runs https://a.example today.",
            // The next heading closes the entry.
            "A. [1]\n\n### [1] A title\n\n### See also\nhttps://a.example",
            // A numbered section is not a source entry.
            "## 1. Background\nA. [1] It is hosted at https://a.example.",
        ] {
            assert_eq!(missing_sources(text), [1], "{text}");
        }
    }

    #[test]
    fn an_interval_from_zero_is_not_a_citation() {
        assert!(missing_sources("Scores lie in [0, 10], weights in [0-1].").is_empty());
        assert_eq!(missing_sources("In [0, 10]. A fact. [10]"), [10]);
    }

    #[test]
    fn brackets_that_are_not_citations_are_ignored() {
        let text = "Use `argv[1]`.\n```c\nx = a[2];\n```\n- [ ] todo\nSince [2024] and [v3].";
        assert!(missing_sources(text).is_empty());
    }

    #[test]
    fn a_doi_or_arxiv_id_is_a_source() {
        for source in [
            "Wolsing, doi:10.1145/3340301.3341123",
            "Wolsing, DOI 10.1145/3340301.3341123",
            "10.1145/3340301.3341123",
            "Wolsing, arXiv:1906.07415",
            "arXiv: hep-th/9901001",
        ] {
            let text = format!("A fact. [1]\n\n[1] {source}");
            assert!(missing_sources(&text).is_empty(), "{source}");
        }
        assert_eq!(missing_sources("A fact. [1]\n\n[1] Wolsing, 2019"), [1]);
        assert_eq!(missing_sources("A fact. [1]\n\n[1] arXiv preprint"), [1]);
    }

    #[test]
    fn one_entry_can_list_several_numbers() {
        for list in [
            "[1-3] https://a.example",
            "- [1, 2, 3] Title, https://a.example",
            "### [1–3] Title\n\nhttps://a.example",
        ] {
            let text = format!("Facts. [1] [2] [3]\n\n{list}");
            assert!(missing_sources(&text).is_empty(), "{list}");
        }
        assert_eq!(
            missing_sources("Facts. [1] [3]\n\n[1-2] https://a.example"),
            [3]
        );
    }

    #[test]
    fn an_interval_with_a_unit_is_not_a_citation() {
        for text in ["CI [5, 12] ms.", "Between [5-12]% of runs.", "[2, 4] GB"] {
            assert!(missing_sources(text).is_empty(), "{text}");
        }
        assert_eq!(missing_sources("Shown [5, 12] many times."), [5, 12]);
        assert_eq!(missing_sources("Shown [5] ms."), [5]);
    }

    #[test]
    fn numbered_prose_is_not_a_source() {
        for text in [
            "A claim. [1]\n\n1. It is hosted at https://a.example today.\n\nIt closed in May.",
            "1. It is hosted at https://a.example today.\n\nA claim. [1]",
            "1. It is hosted at https://a.example today.\nA claim. [1]",
            "A claim. [1]\n\n1. Hosted at https://a.example.\n\n## Limits\n\nNone.",
            "1. A claim [1], unlike https://a.example",
            "A claim. [1]\n\n## Resources used\n1. See https://a.example.\n\nIt closed in May.",
        ] {
            assert_eq!(missing_sources(text), [1], "{text}");
        }
    }

    #[test]
    fn a_numbered_source_list_needs_a_title_only_when_text_follows() {
        for text in [
            "A. [1]\n\n## Sources\n\nRead in May.\n\n1. T, https://a.example\n\n## Limits\nNone.",
            "A. [1]\n\n## 4. 參考資料\n1. https://a.example\n\n以上為全部內容。",
            "A. [1]\n\n**資料來源：**\n\n1. T\n   https://a.example\n\nWritten in May.",
            "A. [1]\n\n## Källor\n1. https://a.example\n\nRESEARCH_COMPLETE",
            "A. [1]\n\n1. T\n\n   https://a.example\n",
        ] {
            assert!(missing_sources(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn subheadings_group_a_source_list_without_ending_it() {
        let grouped = "A. [1] B. [2]\n\n## 參考資料\n\n### 官方文件\n1. T, https://a.example\n\n### 社群\n2. U, https://b.example\n\n## 限制\n無。";
        assert!(missing_sources(grouped).is_empty());
        let first =
            "# 報告\n\n## 資料來源\n\n### 官方文件\n1. T, https://a.example\n\n## 發現\n\nA. [1]";
        assert!(missing_sources(first).is_empty());
        for next in ["## 步驟", "# 附錄"] {
            let ended = format!(
                "A. [1] B. [2]\n\n## 參考資料\n\n1. T, https://a.example\n\n{next}\n\n2. 開 https://b.example\n\n完。"
            );
            assert_eq!(missing_sources(&ended), [2], "{next}");
        }
    }

    #[test]
    fn a_report_title_that_names_sources_does_not_cover_its_sections() {
        let text = "# 台灣電力的主要來源\n\nA. [1]\n\n## 步驟\n\n1. 開 https://a.example\n\n完。";
        assert_eq!(missing_sources(text), [1]);
    }

    #[test]
    fn a_label_naming_sources_titles_the_numbered_list_below_it() {
        let under = |label: &str| format!("A. [1]\n\n{label}\n\n1. T, https://a.example\n\n以上。");
        for label in [
            "**參考連結：**",
            "**Source list**",
            "Reference links:",
            "詳見以下來源：",
            "- **參考連結**",
            "請參考以下連結：",
            "**Links**",
        ] {
            assert!(missing_sources(&under(label)).is_empty(), "{label}");
        }
        for label in ["**安裝步驟：**", "請參考以下步驟：", "**參考架構：**"] {
            assert_eq!(missing_sources(&under(label)), [1], "{label}");
        }
        // The list above the label stays numbered prose.
        let prose = "A. [1] B. [2]\n\n1. 開 https://a.example\n2. 開 https://b.example\n\n**參考連結：**\n\n1. T, https://a.example";
        assert_eq!(missing_sources(prose), [2]);
    }

    #[test]
    fn a_heading_that_only_mentions_sources_does_not_title_a_list() {
        let under =
            |heading: &str| format!("A. [1]\n\n{heading}\n1. T, https://a.example\n\n以上。");
        for heading in [
            "## Weak references in Rust",
            "## Configuring data sources in Grafana",
            "## Sources of error",
            "## Source code",
            "## Reference architecture",
            "## 引用計數的實作",
            "## 流量來源分析",
            "## 參考架構說明",
            "## 3. 参考设计",
        ] {
            assert_eq!(missing_sources(&under(heading)), [1], "{heading}");
        }
        for heading in [
            "## Reference",
            "## Source list",
            "## Sources and notes",
            "## Appendix A: Primary sources consulted",
            "## Fontes",
            "## Quellenverzeichnis",
            "## ソース",
            "## 相關文獻",
            "## 7. 引用來源",
            "## 引用清單",
            "## 參考書目",
            "## Sources reviewed",
            "## 參考資料如下",
            "## 資料來源（依引用順序）",
            "## 參考資料與延伸閱讀",
            "## 參考架構與參考資料",
            "## 參考方法論文獻",
        ] {
            assert!(missing_sources(&under(heading)).is_empty(), "{heading}");
        }
    }

    /// Text alone cannot tell these from citations, which is why the loop
    /// bounds how often they can send it round again.
    #[test]
    fn a_quoted_citation_and_a_bare_interval_still_read_as_unsourced() {
        let quoted = "They write \"as shown in [15]\". [1]\n\n[1] https://a.example";
        assert_eq!(missing_sources(quoted), [15]);
        let interval = "It lies in [5, 12]. [1]\n\n[1] https://a.example";
        assert_eq!(missing_sources(interval), [5, 12]);
    }
}
