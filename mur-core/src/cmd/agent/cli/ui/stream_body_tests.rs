use super::*;
use crate::cmd::agent::cli::theme::ANSI;

const TABLE: &str = "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n";

fn text(lines: &[Line<'static>]) -> Vec<String> {
    lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect()
}

#[test]
fn header_plus_delimiter_confirms_a_table() {
    let s = format!("intro\n\n{TABLE}\nafter\n");
    let t = table_spans(&s);
    assert_eq!(t.len(), 1);
    assert_eq!(t[0].start, 7);
    assert_eq!(t[0].rows_end, 7 + TABLE.len());
    assert!(t[0].closed);
    assert_eq!(t[0].end, 7 + TABLE.len() + 1);
}

#[test]
fn a_lone_pipe_line_is_prose() {
    assert!(table_spans("| just a line with a pipe\nmore prose\n").is_empty());
    // A pipeless header under a line of prose is more prose (#2765).
    assert!(
        table_spans("intro\na | b\n---|---\n").is_empty(),
        "pipeless header mid-paragraph"
    );
    // Delimiter cell count must match the header.
    assert!(table_spans("| a | b |\n|---|\n").is_empty());
}

#[test]
fn a_table_inside_a_fence_stays_code() {
    let s = format!("```\n{TABLE}```\n");
    assert!(table_spans(&s).is_empty());
}

#[test]
fn delimiter_still_arriving_does_not_confirm() {
    assert!(table_spans("| a | b |\n|---|--").is_empty());
}

#[test]
fn open_table_counts_only_complete_rows() {
    let s = "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 |";
    let t = table_spans(s);
    assert_eq!(t.len(), 1);
    assert!(!t[0].closed);
    assert_eq!(t[0].rows_end, s.rfind('\n').unwrap() + 1);
}

#[test]
fn a_heading_or_fence_closes_a_table() {
    let h = format!("{TABLE}## next\n");
    let t = table_spans(&h)[0];
    assert!(t.closed);
    assert_eq!(t.end, TABLE.len(), "next block starts at the heading");
    let f = format!("{TABLE}```\ncode\n```\n");
    assert!(table_spans(&f)[0].closed);
}

#[test]
fn table_head_is_a_cut_even_without_a_blank_line() {
    let s = format!("intro line:\n{TABLE}");
    assert_eq!(next_cut_after(&s, 0), Some("intro line:\n".len()));
    assert!(is_cut(&s, "intro line:\n".len()));
}

#[test]
fn streaming_table_renders_complete_rows_only() {
    let s = "| name | v |\n|---|---|\n| alpha | 1 |\n| bet";
    let out = text(&body_lines(s, 60, &ANSI, 0)).join("\n");
    assert!(out.contains('╭'), "drawn as a table: {out}");
    assert!(out.contains("alpha"));
    assert!(!out.contains("bet"), "the half row is held back: {out}");
    assert!(!out.contains("|---|"), "no raw delimiter: {out}");
}

#[test]
fn prose_around_a_closed_table_stays_raw() {
    let s = format!("**intro**\n\n{TABLE}\ntail");
    let out = text(&body_lines(&s, 60, &ANSI, 0)).join("\n");
    assert!(out.contains("**intro**"), "prose is raw while streaming");
    assert!(out.contains('╰'));
    assert!(out.ends_with("tail"));
}

#[test]
fn trimming_keeps_the_header_and_newest_row() {
    let mut s = String::from("| col | val |\n|---|---|\n");
    for i in 0..20 {
        s.push_str(&format!("| r{i:02} | {i} |\n"));
    }
    let full = body_lines(&s, 60, &ANSI, 0).len();
    let trimmed = text(&body_lines(&s, 60, &ANSI, 10));
    assert!(trimmed.len() <= full - 10, "{} vs {full}", trimmed.len());
    let joined = trimmed.join("\n");
    assert!(joined.contains("col"), "header stays: {joined}");
    assert!(joined.contains("r19"), "newest row stays");
    assert!(!joined.contains("r00"), "oldest row elided");
    assert!(joined.contains("earlier rows"), "marker shown");
}

#[test]
fn trimming_never_drops_the_last_row() {
    let s = "| a |\n|---|\n| only |\n";
    let out = text(&body_lines(s, 60, &ANSI, 50)).join("\n");
    assert!(out.contains("only"));
    assert!(!out.contains("earlier rows"));
}

#[test]
fn a_row_with_extra_cells_ends_the_table() {
    let s = "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |glued words\n";
    let t = table_spans(s)[0];
    assert!(t.closed);
    assert_eq!(&s[t.end..], "| 3 | 4 |glued words\n");
}

#[test]
fn another_marker_inside_a_fence_does_not_close_it() {
    // Review on #2743: a `~~~` line inside a backtick fence toggled the old
    // detector out of code, so the table pasted after it was "confirmed".
    for s in [
        format!("```\n~~~\n{TABLE}```\n"),
        format!("~~~\n```\n{TABLE}~~~\n"),
        format!("````\n```\n{TABLE}````\n"),
    ] {
        assert!(table_spans(&s).is_empty(), "table inside a fence:\n{s}");
        assert!(
            next_cut_after(&s, 0).is_none_or(|c| c == s.len()),
            "no cut inside the fence:\n{s}"
        );
    }
    // The fence really closes, and a table after it is a table.
    let s = format!("```\n~~~\n```\n\n{TABLE}");
    assert_eq!(table_spans(&s).len(), 1);
}

#[test]
fn an_undecided_pipe_row_is_held_out_of_a_raw_commit() {
    let head = "prose a\nprose b\n";
    let hdr = "| a | b |\n";
    // Next line not here yet, or still arriving: hold the header back.
    for tail in ["", "|---", "| no"] {
        let s = format!("{head}{hdr}{tail}");
        let end = head.len() + hdr.len();
        assert_eq!(stable_raw_end(&s, end), head.len(), "tail {tail:?}");
    }
    // Delimiter arrived: still held (the table spill takes it from here).
    let s = format!("{head}{hdr}|---|---|\n");
    assert_eq!(stable_raw_end(&s, head.len() + hdr.len()), head.len());
    // Next line is complete prose: the pipe row was prose, commit it.
    let s = format!("{head}{hdr}more prose\n");
    let end = head.len() + hdr.len();
    assert_eq!(stable_raw_end(&s, end), end);
    // Not a pipe row, or inside a fence: nothing to hold.
    assert_eq!(stable_raw_end(head, head.len()), head.len());
    let s = format!("```\n{hdr}");
    assert_eq!(stable_raw_end(&s, s.len()), s.len());
}

#[test]
fn atx_heading_rule() {
    // (line, heading?)
    let cases = [
        ("# h\n", true),
        ("###### h\n", true),
        ("#\n", true),
        ("##", true),
        ("#\th\n", true),
        ("   ## h\n", true),
        ("    ## h\n", false),
        ("####### h\n", false),
        ("#hashtag\n", false),
        ("#123 is the issue\n", false),
        ("x # y\n", false),
    ];
    for (line, want) in cases {
        assert_eq!(is_atx_heading(line), want, "{line:?}");
    }
}

#[test]
fn a_hashtag_row_does_not_end_a_table() {
    // Issue #2751: `#hashtag` is text, so GFM keeps it in the table as a row.
    let s = format!("{TABLE}#hashtag\n| 5 | 6 |\n");
    let t = table_spans(&s);
    assert_eq!(t.len(), 1);
    assert!(!t[0].closed, "a hashtag line must not close the table");
    assert_eq!(t[0].rows_end, s.len());
}

#[test]
fn a_bare_hash_still_streaming_does_not_close_a_table() {
    // `#` with nothing after it yet could become `# h` or `#hashtag`; closing
    // here would spill the table before the next byte decides (review of #2752).
    for tail in ["#", "######", "   ##"] {
        let s = format!("{TABLE}{tail}");
        let t = table_spans(&s);
        assert_eq!(t.len(), 1, "{tail:?}");
        assert!(!t[0].closed, "undecided {tail:?} must not close the table");
        assert_eq!(t[0].rows_end, TABLE.len(), "{tail:?}");
    }
    // Once whitespace or a newline follows, it is a heading and closes.
    for tail in ["# ", "##\t", "#\n"] {
        let s = format!("{TABLE}{tail}");
        assert!(table_spans(&s)[0].closed, "{tail:?} is a heading");
    }
    // Seven hashes or a four-space indent can never become a heading: once the
    // line ends it is a plain row, never a close.
    for tail in ["#######", "    #"] {
        let s = format!("{TABLE}{tail}");
        assert!(!table_spans(&s)[0].closed, "{tail:?} mid-stream");
        let s = format!("{TABLE}{tail}\n");
        let t = table_spans(&s)[0];
        assert!(!t.closed, "{tail:?} is a row");
        assert_eq!(t.rows_end, s.len(), "{tail:?} is a row");
    }
}

/// Byte offset where pulldown-cmark (the renderer's parser) ends the first table.
fn pulldown_table_end(text: &str) -> Option<usize> {
    use pulldown_cmark::{Event, Options, Parser, Tag};
    Parser::new_ext(text, Options::all())
        .into_offset_iter()
        .find_map(|(ev, r)| matches!(ev, Event::Start(Tag::Table(_))).then_some(r.end))
}

#[test]
fn table_end_agrees_with_pulldown_cmark_around_hashes() {
    for next in [
        "## next\n",
        "# h\n",
        "#hashtag\n",
        "#123 done\n",
        "####### seven\n",
    ] {
        let s = format!("{TABLE}{next}\ntail\n");
        let ours = table_spans(&s)[0];
        let theirs = pulldown_table_end(&s).expect("pulldown sees a table");
        assert_eq!(ours.rows_end, theirs, "table end differs before {next:?}");
    }
}

/// First table pulldown-cmark draws in `text`, as (start, end) offsets.
fn pulldown_table(text: &str) -> Option<(usize, usize)> {
    use pulldown_cmark::{Event, Options, Parser, Tag};
    Parser::new_ext(text, Options::all())
        .into_offset_iter()
        .find_map(|(ev, r)| matches!(ev, Event::Start(Tag::Table(_))).then_some((r.start, r.end)))
}

/// Whole-PR review on #2761: table detection trimmed Unicode spaces as the
/// Setext scan no longer did, so `| a |<NBSP>` / `|---|` was a table here
/// and a heading's text to the renderer. Only the renderer's ASCII
/// whitespace counts, and a delimiter row takes only spaces.
#[test]
fn review7_table_whitespace_matches_the_renderer() {
    for text in [
        "| a |\u{a0}\n|---|\n===\n",
        "| a | b |\u{a0}\n|---|---|\n| 1 | 2 |\n",
        "| a | b |\x0b\n|---|---|\n| 1 | 2 |\n",
        "| a |\n|\t---|\n| 1 |\n",
        "| a |\n|---|\x0b\n| 1 |\n",
        "| a |\n|---|\n\u{a0}\nnext\n",
        "| a |\n|---|\n\x0b\nnext\n",
        "| a |\n|---|\n| 1 |\n \t\nnext\n",
        "|\u{a0}a |\n|---|\n| 1 |\n",
        "| a |\n|---|\n| 1 |\u{a0}\n| 2 |\n",
        // Cells are counted as the renderer counts them, escapes included.
        "| a \\| b |\n|---|\n| 1 |\n",
        "| a \\| b |\n|---|---|\n| 1 | 2 |\n",
        "| a | b |\n|:--|--:|\n| 1 | 2 |\n",
        "| a | b |\n|---|\n| 1 | 2 |\n",
        "\t| a |\n|---|\n| 1 |\n",
        "\u{a0}| a |\n|---|\n| 1 |\n",
        // A body row's escaped `\|` is no extra cell, so the row stays in.
        "| a | b |\n|---|---|\n| 1 \\| x | 2 |\n| 3 | 4 |\n",
        "| a | b |\r\n|---|---|\r\n| 1 \\| x | 2 |\r\n",
    ] {
        let ours = table_spans(text).first().map(|t| (t.start, t.rows_end));
        assert_eq!(ours, pulldown_table(text), "{text:?}");
    }
}

/// An ATX heading opened by `#` then VT or FF ends a table, as `# ` does.
#[test]
fn review7_atx_heading_after_vt_ff_closes_a_table() {
    for next in ["#\x0bh\n", "#\x0ch\n", "##\x0b\n"] {
        let s = format!("{TABLE}{next}\ntail\n");
        let t = table_spans(&s)[0];
        assert!(t.closed, "{next:?}");
        assert_eq!(Some(t.rows_end), pulldown_table_end(&s), "{next:?}");
    }
}

/// A delimiter row with no leading `|` confirms a `|` header only where
/// the header opens a paragraph — there the renderer draws a table (#2765).
/// Under a list item or a quote it draws none, and one seen there would hold
/// the band until a blank line.
#[test]
fn review7_pipeless_delimiter_row_confirms_no_table() {
    for text in [
        "1. one\n| a | b |\n--- | ---\n",
        "> q\n| a | b |\n--- | ---\n",
    ] {
        assert!(table_spans(text).is_empty(), "{text:?}");
    }
    let s = "1. one\n| a | b |\n--- | ---\n";
    let end = "1. one\n| a | b |\n".len();
    assert_eq!(stable_raw_end(s, end), end, "{s:?}");
    let text = "| a | b |\n--- | ---\n| 1 | 2 |\n";
    let ours = table_spans(text).first().map(|t| (t.start, t.rows_end));
    assert_eq!(ours, pulldown_table(text), "{text:?}");
}

/// A `|` header indented four or more spaces is indented code to the
/// renderer, so the holdback must not confirm a table from it; three spaces
/// still opens one.
#[test]
fn review7_four_space_indented_header_confirms_no_table() {
    for text in [
        "    | a |\n|---|\n| 1 |\n",
        "    | a | b |\n|---|---|\n| 1 | 2 |\n",
    ] {
        assert!(table_spans(text).is_empty(), "{text:?}");
    }
    assert_eq!(table_spans("   | a |\n|---|\n| 1 |\n").len(), 1);
}

/// Whole-PR review on #2775: a `|` header and delimiter inside an HTML block
/// are HTML text to the renderer, and an HTML block opening right after a
/// table ends it. Every case is checked against pulldown-cmark.
#[test]
fn review8_html_blocks_match_the_renderer() {
    for text in [
        "<div>\n| a |\n|---|\nordinary text\nmore text\n",
        "<div>\n| a | b |\n|---|---|\n| 1 | 2 |\n",
        "<pre>\n| a |\n|---|\n| 1 |\n</pre>\nafter\n",
        "<!--\n| a |\n|---|\n| 1 |\n-->\nafter\n",
        "<div>\n\n| a |\n|---|\n| 1 |\n",
        "| a |\n|---|\n| 1 |\n<div>\nx\n",
        "| a |\n|---|\n| 1 |\n<!-- c\n| 2 |\n",
        "| a |\n|---|\n| 1 |\n<pre>\n| 2 |\n",
        "<!-- c -->\n| a |\n|---|\n| 1 |\n",
        "<custom-tag>\n| a |\n|---|\n| 1 |\n",
    ] {
        let ours = table_spans(text).first().map(|t| (t.start, t.rows_end));
        assert_eq!(ours, pulldown_table(text), "{text:?}");
    }
}

/// Streaming the HTML case line by line never holds a table open, so the
/// spill is never stuck behind it (#2775 review).
#[test]
fn review8_streamed_html_block_never_holds_a_table() {
    let text = "<div>\n| a |\n|---|\nordinary text\nmore text\n";
    let mut end = 0;
    for line in text.split_inclusive('\n') {
        end += line.len();
        let prefix = &text[..end];
        assert!(table_spans(prefix).is_empty(), "{prefix:?}");
        assert_eq!(stable_raw_end(prefix, end), end, "{prefix:?}");
    }
}

/// Tabs in a header's indent count to the next multiple of four columns, so
/// any tab there makes it indented code to the renderer.
#[test]
fn review8_tab_indented_header_matches_the_renderer() {
    for text in [
        "\t| a |\n|---|\n| 1 |\n",
        "  \t| a |\n|---|\n| 1 |\n",
        " \t | a |\n|---|\n| 1 |\n",
        "   | a |\n|---|\n| 1 |\n",
    ] {
        // Our span starts at the line, the renderer's past its indent.
        let ours = table_spans(text).first().map(|t| t.rows_end);
        assert_eq!(ours, pulldown_table(text).map(|t| t.1), "{text:?}");
    }
}

// ---- #2765: pipeless tables ----

const PIPELESS: &str = "a | b\n--- | ---\n1 | 2\n3 | 4\n";

/// A table whose rows have no leading `|` is a table to the renderer, so the
/// holdback finds it where the renderer does: at the start of the reply,
/// after a blank line, a heading, a thematic break or a fence — and not under
/// a line of prose, a list item or a quote, where it is more paragraph text.
#[test]
fn pipeless_tables_are_found_where_the_renderer_draws_them() {
    for text in [
        PIPELESS.to_string(),
        format!("intro\n\n{PIPELESS}\nafter\n"),
        format!("# Title\n{PIPELESS}"),
        format!("***\n{PIPELESS}"),
        format!("```\ncode\n```\n{PIPELESS}"),
        format!("Title\n=====\n{PIPELESS}"),
        format!("intro\n{PIPELESS}"),
        format!("- item\n{PIPELESS}"),
        format!("> quote\n{PIPELESS}"),
        format!("```\n{PIPELESS}```\n"),
        "a | b\n:-- | --:\nx | y\n".to_string(),
        "a | b | c\n--- | ---\n1 | 2\n".to_string(),
        "a \\| b\n--- | ---\n".to_string(),
        "- a | b\n--- | ---\n".to_string(),
        "1. a | b\n--- | ---\n".to_string(),
        "## a | b\n--- | ---\n".to_string(),
        "    a | b\n--- | ---\n".to_string(),
        "a | b\u{a0}\n--- | ---\n1 | 2\n".to_string(),
        "a |\n--- |\n1 |\n".to_string(),
        "| a | b\n--- | ---\n".to_string(),
    ] {
        let ours = table_spans(&text).first().map(|t| (t.start, t.rows_end));
        assert_eq!(ours, pulldown_table(&text), "{text:?}");
    }
}

/// A pipeless header is held out of a raw commit until the next line
/// decides it, exactly as a `|`-led one is.
#[test]
fn an_undecided_pipeless_header_is_held_out_of_a_raw_commit() {
    let head = "prose a\n\n";
    let hdr = "a | b\n";
    let end = head.len() + hdr.len();
    for tail in ["", "---", "--- | ---"] {
        let s = format!("{head}{hdr}{tail}");
        assert_eq!(stable_raw_end(&s, end), head.len(), "tail {tail:?}");
    }
    // Delimiter arrived: still held (the table spill takes it from here).
    let s = format!("{head}{hdr}--- | ---\n");
    assert_eq!(stable_raw_end(&s, end), head.len());
    // Next line is complete prose: the line was prose, commit it.
    let s = format!("{head}{hdr}more prose\n");
    assert_eq!(stable_raw_end(&s, end), end);
    // The whole reply so far is the header: nothing above it to keep.
    assert_eq!(stable_raw_end(hdr, hdr.len()), 0);
}

/// A line holding `|` under a line of prose can never head a table, so it
/// costs no band height; nor does one with no `|` that splits it.
#[test]
fn a_pipe_in_running_prose_is_never_held() {
    for s in [
        "intro line\nuse a | b here\n",
        "- item\nuse a | b here\n",
        "> quote\nuse a | b here\n",
        "\nno pipe here\n",
        "\nescaped \\| pipe\n",
        "```\nuse a | b here\n",
    ] {
        assert_eq!(stable_raw_end(s, s.len()), s.len(), "{s:?}");
    }
    // Opening a paragraph, it is held until the next line decides.
    let s = "intro\n\nuse a | b here\n";
    assert_eq!(stable_raw_end(s, s.len()), "intro\n\n".len());
}

/// A pipeless table closes as a `|`-led one does, and the renderer agrees on
/// where its rows end.
#[test]
fn a_pipeless_table_closes_where_the_renderer_ends_it() {
    for next in ["\n", "# h\n", "```\n"] {
        let s = format!("{PIPELESS}{next}tail\n");
        let t = table_spans(&s)[0];
        assert!(t.closed, "{next:?}");
        assert_eq!(Some(t.rows_end), pulldown_table_end(&s), "{next:?}");
    }
    // A row with no `|` is still a row of the table.
    let s = format!("{PIPELESS}more\n");
    let t = table_spans(&s)[0];
    assert!(!t.closed);
    assert_eq!(t.rows_end, s.len());
}
