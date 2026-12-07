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
    // The next line is complete prose: Title was prose, commit it.
    let s = format!("{head}Title\nmore\n");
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
        "intro\n\n| a | b |\n",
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
        leading("Title\n===\nrest\n"),
        Some(Setext {
            start: 0,
            underline: 6,
            end: 10,
            complete: true
        })
    );
    assert_eq!(leading("intro\n\nTitle\n===\n"), None);
}
