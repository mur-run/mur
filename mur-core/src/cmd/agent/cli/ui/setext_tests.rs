use super::*;
use pulldown_cmark::{Event, Options, Parser, Tag};

/// Line index of byte offset `at` (the renderer's ranges skip indentation).
fn line_of(text: &str, at: usize) -> usize {
    text[..at].matches('\n').count()
}

/// Lines where pulldown-cmark (the renderer) opens a Setext heading.
fn renderer_setext_starts(text: &str) -> Vec<usize> {
    Parser::new_ext(text, Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES)
        .into_offset_iter()
        .filter_map(|(ev, r)| match ev {
            Event::Start(Tag::Heading { .. }) if !text[r.clone()].starts_with('#') => {
                Some(line_of(text, r.start))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn every_heading_found_is_one_the_renderer_draws() {
    let cases = [
        "Title\n=====\n",
        "Title\n-----\n",
        "a\nb\n===\n",
        "para\n\nTitle\n===\nafter\n",
        "  Title\n  ---\n",
        "Title\n=\n",
        "```\nTitle\n===\n```\n",
        "- item\n---\n",
        "- item\ntext\n===\n",
        "> quoted\n===\n",
        "| a | b |\n|---|---|\n",
        "# atx\n===\n",
        "***\n---\n",
        "    code\n---\n",
        "1. one\n---\n",
        "<div>\n---\n",
        "Title\n== x\n",
        "Title\n    ===\n",
    ];
    for text in cases {
        let ours: Vec<usize> = headings(text)
            .iter()
            .map(|h| line_of(text, h.start))
            .collect();
        let theirs = renderer_setext_starts(text);
        for s in &ours {
            assert!(
                theirs.contains(s),
                "false heading at {s} in {text:?}: {theirs:?}"
            );
        }
    }
    // And the plain shapes are not missed.
    for text in [
        "Title\n=====\n",
        "Title\n-----\n",
        "a\nb\n===\n",
        "para\n\nTitle\n===\n",
    ] {
        assert_eq!(
            headings(text).len(),
            renderer_setext_starts(text).len(),
            "{text:?}"
        );
    }
}

#[test]
fn a_trailing_text_line_is_held_until_its_next_line_completes() {
    let head = "intro\n\n";
    let s = format!("{head}Title\n");
    let end = s.len();
    // Nothing after it yet, or the next line still arriving.
    assert_eq!(raw_end(&s, 0, end), head.len());
    for tail in ["=", "--", "more"] {
        let s = format!("{head}Title\n{tail}");
        assert_eq!(raw_end(&s, 0, end), head.len(), "tail {tail:?}");
    }
    // The next line is complete text: an underline after it would still
    // make both lines the heading, so the whole paragraph is held.
    let s = format!("{head}Title\nmore\n");
    assert_eq!(raw_end(&s, 0, end), head.len());
    assert_eq!(raw_end(&s, 0, s.len()), head.len());
    // The paragraph has ended (a blank line): it was prose, commit it.
    let s = format!("{head}Title\nmore\n\n");
    assert_eq!(raw_end(&s, 0, end), end);
    assert_eq!(raw_end(&s, 0, s.len()), s.len());
    // Or a block that interrupts it (a list item).
    let s = format!("{head}Title\n- item\n");
    assert_eq!(raw_end(&s, 0, end), end);
    // The next line is the underline: hold Title (it goes up as a heading).
    let s = format!("{head}Title\n===\n");
    assert_eq!(raw_end(&s, 0, end), head.len());
    // A commit reaching past the underline stops above the heading's text.
    assert_eq!(raw_end(&s, 0, s.len()), head.len());
}

#[test]
fn only_paragraph_text_is_held() {
    for s in [
        "intro\n\n- item\n",
        "intro\n\n> quote\n",
        "intro\n\n| a | b |\n|---|---|\n",
        "intro\n\n<div>\n",
        "intro\n\n# atx\n",
        "intro\n\n```\ncode\n",
        "intro\n\n---\n",
    ] {
        assert_eq!(raw_end(s, 0, s.len()), s.len(), "{s:?}");
    }
}

#[test]
fn the_hold_never_reaches_behind_the_committed_prefix() {
    // `from` already sits past the text line (a torn block): nothing to hold.
    let s = "a\nb\n";
    assert_eq!(raw_end(s, 4, 4), 4);
    assert_eq!(raw_end(s, 2, 4), 2);
}

#[test]
fn a_complete_heading_is_a_cut_at_its_edges_and_text_lines() {
    let s = "intro\n\na\nTitle\n===\nafter\n";
    let a = s.find("a\n").unwrap();
    let title = s.find("Title").unwrap();
    let under = s.find("===").unwrap();
    let end = s.find("after").unwrap();
    for at in [a, title, end] {
        assert!(is_cut(s, at), "{at}");
    }
    assert!(!is_cut(s, under), "the underline alone is a paragraph");
    assert_eq!(cuts(s).collect::<Vec<_>>(), vec![a, end]);
    // An underline still arriving is not a heading yet.
    let s = "Title\n===";
    assert!(cuts(s).next().is_none());
    assert!(!is_cut(s, 0));
}

#[test]
fn leading_finds_only_a_heading_at_the_head() {
    assert_eq!(
        leading("Title\n===\nrest\n", 0),
        Some(Setext {
            start: 0,
            underline: 6,
            end: 10,
            complete: true
        })
    );
    assert_eq!(leading("intro\n\nTitle\n===\n", 0), None);
}

/// A commit point inside an HTML block: the tail alone reads `Not a title` /
/// `===` as a heading, but the block it sits in makes it HTML text.
#[test]
fn leading_inside_an_html_block_is_no_heading() {
    let s = "<div>\n***\nNot a title\n===\n\n";
    let at = s.find("Not").unwrap();
    assert_eq!(leading(s, at), None);
}

// ---- Review on #2761: reproductions ----

/// Finding 1: a table whose rows have no leading `|` is a table to the
/// renderer, never a Setext heading.
#[test]
fn review1_a_pipeless_table_is_never_a_heading() {
    for text in [
        "a | b\n--- | ---\nrow\n===\n",
        "a | b\n--- | ---\nrow\n---\n",
        "intro\n\na | b\n:-- | --:\nx | y\n===\n",
    ] {
        let ours: Vec<usize> = headings(text)
            .iter()
            .map(|h| line_of(text, h.start))
            .collect();
        let theirs = renderer_setext_starts(text);
        assert!(
            ours.iter().all(|s| theirs.contains(s)),
            "false heading in {text:?}: ours {ours:?} theirs {theirs:?}"
        );
    }
}

/// Finding 2: paragraph text that merely starts with `<` or `|` is still a
/// heading to the renderer, so its line must be held like any other.
#[test]
fn review2_text_opening_with_angle_or_pipe_is_held() {
    for line in [
        "<https://example.com>\n",
        "| title\n",
        "<b>bold</b> words\n",
    ] {
        let text = format!("{line}===\n");
        assert_eq!(
            headings(&text).len(),
            renderer_setext_starts(&text).len(),
            "{text:?}"
        );
        let s = format!("intro\n\n{line}");
        assert_eq!(
            raw_end(&s, 0, s.len()),
            "intro\n\n".len(),
            "not held: {s:?}"
        );
    }
}

/// Finding 3: every line of a multi-line Setext heading is held, not only
/// the last one.
#[test]
fn review3_a_multi_line_heading_is_held_whole() {
    let head = "intro\n\n";
    let s = format!("{head}first\nsecond\n");
    assert_eq!(raw_end(&s, 0, s.len()), head.len(), "{s:?}");
    let s = format!("{head}first\nsecond\n===\n");
    let second = s.find("second").unwrap();
    assert_eq!(raw_end(&s, 0, second), head.len(), "{s:?}");
}

// ---- Second review on #2761: reproductions ----

/// Headings found, as first-line indices, must match the renderer exactly.
fn assert_same_as_renderer(text: &str) {
    let ours: Vec<usize> = headings(text)
        .iter()
        .map(|h| line_of(text, h.start))
        .collect();
    assert_eq!(ours, renderer_setext_starts(text), "{text:?}");
}

/// Finding A: a delimiter-shaped line is a table only under a header with
/// as many cells; otherwise it is paragraph text and can be a heading.
#[test]
fn review_a_delimiter_shape_without_matching_header_is_text() {
    for text in [
        "| -\n===\n",
        "a | b\n| -\n===\n",
        "a | b | c\n--- | ---\n===\n",
        // Still tables: no heading.
        "| a\n| -\n===\n",
        "a | b\n--- | ---\nrow\n===\n",
        "a \\| b | c\n--- | ---\n===\n",
    ] {
        assert_same_as_renderer(text);
    }
    let s = "intro\n\n| -\n";
    assert_eq!(raw_end(s, 0, s.len()), "intro\n\n".len(), "{s:?}");
}

/// Finding B: inside a paragraph only a non-empty list item, ordered from 1,
/// starts a list (CommonMark 5.2); any other marker continues the paragraph.
#[test]
fn review_b_list_markers_that_cannot_interrupt_continue_the_paragraph() {
    for text in [
        "first\n2. item\n===\n",
        "first\n2) x\n===\n",
        "first\n1.\n===\n",
        "first\n*\n===\n",
        "first\n+\n===\n",
        "first\n- \n===\n",
        // These do start a list: no heading.
        "first\n1. item\n===\n",
        "first\n- item\n===\n",
        "2. item\n===\n",
    ] {
        assert_same_as_renderer(text);
    }
    let head = "intro\n\n";
    let s = format!("{head}first\n2. item\n");
    assert_eq!(raw_end(&s, 0, s.len()), head.len(), "{s:?}");
}

// ---- Third review on #2761: reproductions ----
// The oracle is the renderer (pulldown-cmark's `scan_table_head` and its
// header pipe count), not the GFM spec: where the two differ, the renderer
// decides what is drawn.

/// Finding A-1: a delimiter row is checked cell by cell. Every `|`-closed
/// cell needs a `-`, and only space, `:`, `-` and `|` may appear.
#[test]
fn review3_a1_delimiter_rows_are_checked_cell_by_cell() {
    for text in [
        "a | b\n: | -\n===\n",
        "a | b | c\n-||-\n===\n",
        "a | b\n:-\t| -\n===\n",
        // The renderer's own laxness: the last, unclosed cell needs no `-`.
        "a | b\n- | :\n===\n",
        "a | b\n--- | ---\n===\n",
    ] {
        assert_same_as_renderer(text);
    }
}

/// Finding A-2: header cells are counted once, the renderer's way: a `|`
/// right after a `\` never splits, and a header needs a `|` at all.
#[test]
fn review3_a2_header_cells_are_counted_once_with_escapes() {
    for text in [
        "a \\| b | c\n--- | --- | ---\n===\n",
        "a \\\\| b | c\n--- | --- | ---\n===\n",
        "abc\n-|\n===\n",
        // Still a table: two cells either way.
        "a \\| b | c\n--- | ---\n===\n",
    ] {
        assert_same_as_renderer(text);
    }
}

/// Only a paragraph's first line, or a line opening with `|`, can be a
/// table header; any other paragraph line just continues it.
#[test]
fn review3_a_only_a_first_or_pipe_line_heads_a_table() {
    for text in [
        "intro\na | b\n--- | ---\n===\n",
        // Still a table: a `|` line interrupts the paragraph.
        "intro\n| a | b\n| --- | ---\n===\n",
    ] {
        assert_same_as_renderer(text);
    }
}

// ---- Fourth review on #2761: reproductions ----

/// Only ASCII space, tab, VT and FF are whitespace to the renderer: a
/// non-breaking space after a `|` is cell content, so the `|` still splits
/// and the delimiter row below confirms a table, not a heading.
#[test]
fn review4_unicode_space_is_cell_content_not_whitespace() {
    for text in [
        "a |\u{a0}\n-|-\n===\n",
        "\u{a0}| a\n-|-\n===\n",
        // Not a leading `|` to the renderer, so no table interrupts `intro`.
        "intro\n\u{a0}| a | b\n| - | -\n===\n",
    ] {
        assert_same_as_renderer(text);
    }
    // A confirmed table is never held as a paragraph that could be a heading.
    let s = "a |\u{a0}\n-|-\n===\n";
    assert_eq!(raw_end(s, 0, s.len()), s.len(), "{s:?}");
}

/// A line of only Unicode spaces is paragraph text to the renderer, not a
/// blank line: the paragraph runs through it into the heading.
#[test]
fn review4_unicode_space_line_is_not_blank() {
    for text in [
        "a\n\u{a0}\nb\n===\n",
        "a\n\u{2003}\n===\n",
        "Title\n=== \u{a0}\n",
    ] {
        assert_same_as_renderer(text);
    }
}

// ---- Fifth review on #2761: reproductions ----

/// Every line shape the holdback recognises, each with VT or FF put at the
/// start or end of one line. The renderer indents only with space and tab,
/// so a leading VT/FF makes the line text; a trailing one is whitespace.
#[test]
fn review5_vt_ff_around_every_shape_match_the_renderer() {
    let bases = [
        "title\n***\n===\n",
        "title\n---\n",
        "title\n===\n",
        "title\n- - -\n===\n",
        "intro\n| a | b\n| - | -\n===\n",
        "a | b\n- | -\n===\n",
        "a\n\nb\n===\n",
        "a\n# h\nb\n===\n",
        "a\n- item\n===\n",
        "a\n1. item\n===\n",
        "a\n> q\n===\n",
        "a\n<div>\n===\n",
        "a\n```\n===\n```\n",
        "intro\n  | a | b\n| - | -\n===\n",
        "a\n-\n===\n",
        "a\nb |\n- |\n===\n",
    ];
    let mut failures = Vec::new();
    for base in bases {
        let lines: Vec<&str> = base.split_inclusive('\n').collect();
        for i in 0..lines.len() {
            for ws in ["\x0b", "\x0c", " \x0b", "\x0b "] {
                for at_start in [true, false] {
                    let text: String = lines
                        .iter()
                        .enumerate()
                        .map(|(j, l)| match (j == i, at_start) {
                            (false, _) => (*l).to_string(),
                            (true, true) => format!("{ws}{l}"),
                            (true, false) => format!("{}{ws}\n", l.trim_end_matches('\n')),
                        })
                        .collect();
                    let ours: Vec<usize> = headings(&text)
                        .iter()
                        .map(|h| line_of(&text, h.start))
                        .collect();
                    let theirs = renderer_setext_starts(&text);
                    if ours != theirs {
                        failures.push(format!("{text:?}: ours {ours:?}, renderer {theirs:?}"));
                    }
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// A line of only VT or FF continues an open paragraph, so the underline
/// below it still makes a heading; outside a paragraph the renderer skips
/// it like a blank line, so it never heads one.
#[test]
fn review5_vt_ff_only_line_continues_a_paragraph_only() {
    for text in [
        "a\n\x0b\n===\n",
        "a\n\x0b\x0c\n===\n",
        "a\n \x0b \n\nb\n===\n",
        "\x0b\n===\n",
        "\x0b \n===\n",
        "\x0c\n---\n",
        "\x0b\nb\n===\n",
        "\x0bx\n===\n",
    ] {
        assert_same_as_renderer(text);
    }
}

// ---- Whole-PR review on #2761 (round 7): reproductions ----

/// An HTML block of type 6 or 7 runs to a blank line, and one of types 1–5
/// to its end tag: a thematic break or ATX heading inside it is HTML text,
/// so nothing in it may become a heading. Once it ends, headings resume.
#[test]
fn review7_html_block_runs_to_its_own_end() {
    for text in [
        "<div>\n***\nTitle\n===\n",
        "<div>\n# h\nTitle\n===\n",
        "<div>\n- - -\nTitle\n---\n",
        "<pre>\n\nTitle\n===\n</pre>\n",
        "<!--\n\nTitle\n===\n-->\n",
        "<?php\n\nTitle\n===\n?>\n",
        "<!-- c -->\nTitle\n===\n",
        "<pre>x</pre>\nTitle\n===\n",
        "<div>\n\nTitle\n===\n",
        "<div>\n\x0b\nTitle\n===\n",
        "<div>\n```\nTitle\n===\n",
        "<div>\n```\n\nTitle\n===\n",
        "a\n<div>\n***\nTitle\n===\n",
    ] {
        assert_same_as_renderer(text);
    }
}

/// The renderer ends an ATX heading's `#` run at any ASCII whitespace,
/// VT and FF included: such a line is a heading, never paragraph text.
#[test]
fn review7_atx_heading_ends_at_vt_or_ff() {
    for text in [
        "before\n#\x0bheading\n===\n",
        "before\n#\x0cheading\n===\n",
        "##\x0bx\n===\n",
        "#\x0b\n===\n",
    ] {
        assert_same_as_renderer(text);
    }
}

/// Edges of the HTML-block scan, each checked against the renderer: a
/// type-1–5 block that ends on its own line, indent, case (pulldown-cmark
/// matches `</pre>` case-sensitively), type 7 yielding to a fence, and a
/// type-6 block interrupting a paragraph, a list or a table.
#[test]
fn review7_html_block_edges_match_the_renderer() {
    for text in [
        "<!-->\nTitle\n===\n",
        "<!DOCTYPE html>\nTitle\n===\n",
        "<DIV>\n***\nTitle\n===\n",
        "<PRE>\n\nTitle\n===\n</PRE>\nT2\n===\n",
        "<PRE>\n\nTitle\n===\n</pre>\nT2\n===\n",
        "<pre>\nx</pre> tail\nT2\n===\n",
        "<!-- a\nb --> c\nT2\n===\n",
        "<custom>\n***\nTitle\n===\n",
        "<custom>\n\nTitle\n===\n",
        "<custom>\n```\n\nx\n```\nTitle\n===\n",
        "a\n<custom>\nTitle\n===\n",
        "- item\n<div>\nTitle\n===\n",
        "<div>\n \t\nTitle\n===\n",
        "<![CDATA[\n\nT\n===\n]]>\nU\n===\n",
        "<div>\n|a|\n|-|\n\nT\n===\n",
        "| a |\n|---|\n<div>\nT\n===\n",
    ] {
        assert_same_as_renderer(text);
    }
}

/// Review on #2775: only the last `HELD_LINES_MAX` lines of an undecided
/// paragraph are held, so a long one keeps committing while it streams.
#[test]
fn the_hold_is_bounded_to_the_paragraphs_last_lines() {
    let head = "intro\n\n";
    let mut s = head.to_string();
    let mut starts = Vec::new();
    for i in 0..10 {
        starts.push(s.len());
        s.push_str(&format!("line {i}\n"));
    }
    let keep = starts[10 - HELD_LINES_MAX];
    assert_eq!(raw_end(&s, 0, s.len()), keep, "{s:?}");
    // A commit ending above the held tail is not pulled back at all.
    assert_eq!(raw_end(&s, 0, starts[5]), starts[5]);
    // Short paragraphs are still held whole.
    let s = format!("{head}a\nb\n");
    assert_eq!(raw_end(&s, 0, s.len()), head.len());
}
