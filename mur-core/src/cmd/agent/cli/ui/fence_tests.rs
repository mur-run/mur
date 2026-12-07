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
    ];
    for s in corpus {
        assert_eq!(ours(s), pulldown(s), "fence lines differ for:\n{s}");
    }
}

/// Quoted fences (#2750). Every consumer of the fence state acts only on a
/// line whose first non-space byte is a fence marker, `|`, `#`, or nothing —
/// never `>`. So a quoted line can neither open a fence for us nor be misread
/// as a table row or a block cut, whatever pulldown-cmark makes of it. What
/// must hold is that the UNQUOTED lines around a quote agree with the renderer.
#[test]
fn quoted_fences_leave_unquoted_lines_agreeing_with_pulldown_cmark() {
    let corpus = [
        "> ```\n> | a | b |\n> |---|---|\n> ```\n",
        "> ```\n> code\n```\nnow code\n```\nprose\n",
        "> ```\n> unclosed in the quote\n\n| a | b |\n|---|---|\n",
        "> > ```\n> > nested\n> > ```\nprose\n",
        "```\n> ```\nstill code\n```\nprose\n",
        "> ~~~\n> ```\n> ~~~\n```\ncode\n",
        "  > ```\n  > x\nafter\n",
    ];
    for s in corpus {
        let quoted: Vec<bool> = s
            .split_inclusive('\n')
            .map(|l| l.trim_start().starts_with('>'))
            .collect();
        let pick = |v: Vec<bool>| -> Vec<bool> {
            v.into_iter()
                .zip(&quoted)
                .filter(|(_, q)| !**q)
                .map(|(b, _)| b)
                .collect()
        };
        assert_eq!(
            pick(ours(s)),
            pick(pulldown(s)),
            "unquoted lines differ for:\n{s}"
        );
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
