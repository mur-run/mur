use super::*;
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag};

/// Per line: whether it belongs to a fenced code block (fence lines included).
fn ours(text: &str) -> Vec<bool> {
    let mut f = FenceState::default();
    text.split_inclusive('\n')
        .map(|l| f.step(l) || f.inside())
        .collect()
}

/// The same, as pulldown-cmark (the renderer's parser) sees it.
fn pulldown(text: &str) -> Vec<bool> {
    let mut ranges = Vec::new();
    for (ev, r) in Parser::new_ext(text, Options::all()).into_offset_iter() {
        if let Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_))) = ev {
            ranges.push(r);
        }
    }
    let mut at = 0usize;
    text.split_inclusive('\n')
        .map(|l| {
            let here = at;
            at += l.len();
            ranges.iter().any(|r| r.contains(&here))
        })
        .collect()
}

#[test]
fn closer_must_match_marker_and_length() {
    // (opener, line, closes?)
    let cases = [
        ("```", "```", true),
        ("```", "````", true),
        ("```", "~~~", false),
        ("~~~", "```", false),
        ("````", "```", false),
        ("````", "`````", true),
        ("~~~~", "~~~", false),
        ("```", "``` rust", false),
        ("```", "```   ", true),
        ("```", "   ```", true),
        ("```rust", "```", true),
    ];
    for (open, line, want) in cases {
        let f = opener(open).unwrap_or_else(|| panic!("{open:?} opens"));
        assert_eq!(f.closed_by(line), want, "{open:?} closed by {line:?}");
    }
}

#[test]
fn openers() {
    for ok in ["```", "~~~", "```rust", "~~~ `x` ok", "  ```sh", "````"] {
        assert!(opener(ok).is_some(), "{ok:?} opens");
    }
    for no in ["``", "~~", "``` a`b", "text ```", "", "---"] {
        assert!(opener(no).is_none(), "{no:?} does not open");
    }
}

#[test]
fn a_tilde_line_inside_a_backtick_fence_stays_code() {
    let s = "```\n~~~\n| a | b |\n```\nafter\n";
    assert_eq!(ours(s), [true, true, true, true, false]);
}

#[test]
fn an_unclosed_fence_runs_to_the_end() {
    assert_eq!(
        ours("x\n```\ncode\n\nmore\n"),
        [false, true, true, true, true]
    );
}

/// Detector and renderer must agree on what is code. Indented fences inside
/// list items are a deliberate departure (see the module doc) and are not in
/// this corpus.
#[test]
fn agrees_with_pulldown_cmark() {
    let corpus = [
        "```\ncode\n```\n",
        "```\n~~~\nstill code\n```\nprose\n",
        "~~~\n```\nstill code\n~~~\nprose\n",
        "````\n```\nstill code\n````\nprose\n",
        "```\ncode\n``` not a closer\nstill code\n```\nprose\n",
        "~~~~\n~~~\nstill code\n~~~~~\nprose\n",
        "prose\n\n```rust\nfn x() {}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n",
        "``` a`b\nnot a fence\n",
        "```\nunclosed\n\nstill code\n",
        "a\n```\nb\n```\nc\n~~~\nd\n~~~\ne\n",
        // Only space and tab indent: after VT, FF or U+00A0 a marker run is
        // text, never a fence (#2761 review).
        "\x0b```\ncode\n```\n",
        "\x0c~~~\ncode\n~~~\n",
        "\u{a0}```\ncode\n```\n",
        "```\ncode\n\x0b```\nstill code\n```\n",
        "```\ncode\n```\x0b\nstill code?\n```\n",
        "```\ncode\n``` \t\nprose\n",
    ];
    for s in corpus {
        assert_eq!(ours(s), pulldown(s), "fence lines differ for:\n{s}");
    }
}

/// Per line: whether the line's text (trailing whitespace excluded) overlaps
/// a block quote's source range in pulldown-cmark. A whitespace-only line
/// counts only when a quote range strictly spans its start. A line inside a
/// fenced code block is code, not quote, even when it starts with `>` —
/// which is why this asks the renderer instead of the first byte.
fn pulldown_quoted(text: &str) -> Vec<bool> {
    let mut ranges = Vec::new();
    for (ev, r) in Parser::new_ext(text, Options::all()).into_offset_iter() {
        if let Event::Start(Tag::BlockQuote(_)) = ev {
            ranges.push(r);
        }
    }
    let mut at = 0usize;
    text.split_inclusive('\n')
        .map(|l| {
            let (here, body) = (at, l.trim_end().len());
            at += l.len();
            // Overlap, not start: an indented quote's range begins after
            // the leading spaces, mid-line.
            ranges.iter().any(|r| r.start < here + body && r.end > here)
        })
        .collect()
}

/// Quoted fences (#2750). Every consumer of the fence state acts only on a
/// line whose first non-space byte is a fence marker, `|`, `#`, or nothing —
/// never `>`. So the detector treats a quoted line as prose: it can neither
/// open a fence for us nor be misread as a table row or a block cut. That is
/// a deliberate departure for the quote's own lines (pulldown-cmark renders a
/// quoted fence as code), and it is pinned here rather than skipped. Every
/// line the renderer does NOT place in a quote must agree with it exactly —
/// including a `>`-led line that sits inside an unquoted fence.
#[test]
fn quoted_fences_agree_with_pulldown_cmark_outside_the_quote() {
    // (input, number of lines the renderer places in a quote)
    let corpus = [
        ("> ```\n> | a | b |\n> |---|---|\n> ```\n", 4),
        ("> ```\n> code\n```\nnow code\n```\nprose\n", 2),
        (
            "> ```\n> unclosed in the quote\n\n| a | b |\n|---|---|\n",
            2,
        ),
        ("> > ```\n> > nested\n> > ```\nprose\n", 3),
        ("```\n> ```\nstill code\n```\nprose\n", 0),
        ("> ~~~\n> ```\n> ~~~\n```\ncode\n", 3),
        ("  > ```\n  > x\nafter\n", 2),
        // Whitespace-only lines: one ends the quote, one sits in a fence.
        ("> ```\n> x\n   \n```\n  \ncode\n```\nprose\n", 2),
        ("```\n \t \n> ```\n```\n\t\nprose\n", 0),
    ];
    for (s, want_quoted) in corpus {
        let (ours, theirs, quoted) = (ours(s), pulldown(s), pulldown_quoted(s));
        assert_eq!(ours.len(), theirs.len(), "line count differs for:\n{s}");
        assert_eq!(
            quoted.iter().filter(|q| **q).count(),
            want_quoted,
            "renderer's quote lines changed for:\n{s}"
        );
        for (i, ((o, t), q)) in ours.iter().zip(&theirs).zip(&quoted).enumerate() {
            let line = s.split_inclusive('\n').nth(i).unwrap_or_default();
            if *q {
                assert!(
                    !o,
                    "quoted line {i} {line:?} must stay prose for us in:\n{s}"
                );
            } else {
                assert_eq!(o, t, "unquoted line {i} {line:?} differs for:\n{s}");
            }
        }
    }
}

#[test]
fn quoted_fence_content_drives_no_scanner() {
    use super::super::band::next_block_end;
    use super::super::stream_body::{stable_raw_end, table_spans};
    let s = "> ```\n> | a | b |\n> |---|---|\n>\n> ```\n";
    assert!(table_spans(s).is_empty(), "no table inside a quoted fence");
    assert_eq!(next_block_end(s), 0, "a `>` line is not a blank cut");
    assert_eq!(stable_raw_end(s, s.len()), s.len(), "nothing held back");
}
