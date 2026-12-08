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
