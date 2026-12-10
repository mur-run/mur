//! Review on #2743: a pipe row whose delimiter had not arrived yet could be
//! committed raw to scrollback when the band overflowed, and the rest of its
//! block — the whole table — was then latched raw behind it. The original
//! tests separated every paragraph with a blank line, the one shape that
//! never takes that path, so this file streams several shapes through every
//! band height and many delta splits and checks the same invariants on each.

use super::table_hold_tests::Run;
use crate::cmd::agent::cli::ui::setext::HELD_LINES_MAX;

/// Prose with no blank lines (the shape that tears), then a table, then prose.
fn dense() -> String {
    let mut s = String::new();
    for i in 0..10 {
        s.push_str(&format!("Para P{i:02} line.\n"));
    }
    s.push_str("| HDRA | HDRB |\n|---|---|\n");
    for i in 0..4 {
        s.push_str(&format!("| T{i:02} | v{i} |\n"));
    }
    s.push_str("\nTail Z00 line.\n");
    s
}

/// The same, paragraphs separated by blank lines.
fn spaced() -> String {
    dense().replace(" line.\n", " line.\n\n")
}

/// Pipe lines that are prose: no delimiter ever follows them.
fn pipe_prose() -> String {
    let mut s = String::new();
    for i in 0..10 {
        s.push_str(&format!("| Pipe Q{i:02} is just prose\n"));
    }
    s.push_str("Tail Z00 line.\n");
    s
}

/// Setext headings (#2749) inside a dense paragraph run and after a blank
/// line, one `=` and one `-` underline each. Committed raw between the text
/// line and its underline, the underline used to land in scrollback as `===`
/// (or `---` as a thematic break).
fn setext_dense() -> String {
    let mut s = String::new();
    for i in 0..5 {
        s.push_str(&format!("Para P{i:02} line.\n"));
    }
    s.push_str("Title S00\n=========\n");
    for i in 0..5 {
        s.push_str(&format!("Body B{i:02} line.\n"));
    }
    s.push_str("Other S01\n---------\nTail Z00 line.\n");
    s
}

/// The same, every line its own paragraph — the heading text then opens a
/// block of its own.
fn setext_spaced() -> String {
    setext_dense()
        .replace(" line.\n", " line.\n\n")
        .replace("=\n", "=\n\n")
        .replace("-\n", "-\n\n")
}

/// Review on #2761: a two-line Setext heading and a heading whose text opens
/// with `<`. (Pipeless tables have their own corpus, `pipeless`.)
fn setext_review() -> String {
    let mut s = String::new();
    for i in 0..4 {
        s.push_str(&format!("Para P{i:02} line.\n"));
    }
    s.push_str("First S00\nSecond S01\n=========\n");
    s.push_str("<https://example.com> S02\n---------\nTail Z00 line.\n");
    s
}

/// A pipeless table (#2765) after a dense paragraph run: its header opens a
/// paragraph, so it needs the blank line above it. Before #2765 its rows
/// streamed raw into scrollback whenever the band overflowed mid-table.
fn pipeless() -> String {
    let mut s = String::new();
    for i in 0..6 {
        s.push_str(&format!("Para P{i:02} line.\n"));
    }
    s.push_str("\nHDRA | HDRB\n--- | ---\n");
    for i in 0..4 {
        s.push_str(&format!("T{i:02} | v{i}\n"));
    }
    s.push_str("\nTail Z00 line.\n");
    s
}

/// Pipeless lines that are prose: each opens a paragraph, so each is held
/// back until the next line decides it, and none may stall the spill.
fn pipeless_prose() -> String {
    let mut s = String::new();
    for i in 0..8 {
        s.push_str(&format!("Pipe Q{i:02} | is just prose\n\n"));
    }
    s.push_str("Tail Z00 line.\n");
    s
}

/// Review on #2775: the HTML-block cases of #2761 review 7 in the streaming
/// matrix. Inside a `<div>` block a thematic break, an ATX heading, pipe
/// rows, a `- - -` and a text line over `===` are HTML text ([`HTML_TEXT`]);
/// the block ends at the blank line and headings resume. A one-line comment
/// ends on its own line. The block's lines carry no marker: the renderer
/// draws nothing for HTML, so they show only where they were committed raw.
/// The block's own `===` is three long on purpose: raw, it is HTML text and
/// may show, and `check` looks for the nine-long runs of the real headings.
fn setext_html() -> String {
    let mut s = String::new();
    for i in 0..4 {
        s.push_str(&format!("Para P{i:02} line.\n"));
    }
    let [atx, title] = HTML_TEXT;
    s.push_str(&format!(
        "<div>\n***\n# {atx}\n| x | y |\n|---|---|\n- - -\n{title}\n===\n\n"
    ));
    s.push_str("Title S00\n=========\n");
    for i in 0..4 {
        s.push_str(&format!("Body B{i:02} line.\n"));
    }
    s.push_str("<!-- c -->\nOther S01\n---------\n");
    // Enough text below the last heading that it spills while streaming.
    for i in 0..9 {
        s.push_str(&format!("Tail Z{i:02} line.\n"));
    }
    s
}

/// Review on #2775: the whitespace cases of #2761 reviews 4, 5 and 7 in the
/// streaming matrix. A NBSP after a `|` is cell content, so `|---|` below
/// it underlines a heading rather than confirming a table; a leading VT
/// makes a line text; trailing VT/FF is whitespace on heading and underline.
fn setext_ws() -> String {
    let mut s = String::new();
    for i in 0..2 {
        s.push_str(&format!("Para P{i:02} line.\n"));
    }
    s.push_str("\n| Hd S00 |\u{a0}\n|---|\n=========\n");
    // List items, which no holdback keeps: a spill stalled at the heading
    // above them leaves them all in the band (see `check`).
    for i in 0..12 {
        s.push_str(&format!("- Body B{i:02} line.\n"));
    }
    s.push_str("\n\x0bLead S01\n=========\nTrail S02\x0c\n---------\x0b\n");
    // Enough text below the last heading that it spills while streaming.
    for i in 0..14 {
        s.push_str(&format!("Tail Z{i:02} line.\n"));
    }
    s
}

/// Lines of [`setext_html`]'s `<div>` block that would be headings outside
/// it. To the renderer they are HTML text, so nothing may style them as one.
const HTML_TEXT: [&str; 2] = ["Not a heading", "Not a title"];

/// The 24-column rule the renderer draws for a thematic break.
const RULE: &str = "────────────────────────";

fn markers(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| {
            w.len() == 3
                && w.as_bytes()[0].is_ascii_uppercase()
                && w[1..].bytes().all(|b| b.is_ascii_digit())
        })
        .map(str::to_string)
        .chain(text.contains("HDRA").then(|| "HDRA".to_string()))
        .collect()
}

/// Markers on the line right above a Setext underline: whatever else of the
/// paragraph spilled, that line is always held, so it must render as a
/// heading. (A thematic-break-shaped `---` is one too: below paragraph text
/// the renderer reads it as an underline.)
///
/// It reads shapes, not blocks: it does not check that the line above is
/// paragraph text, so it is only right for corpora whose every `===`/`---`
/// run closes a paragraph. Underlines inside an HTML block sit below
/// [`HTML_TEXT`] lines, which carry no marker and are checked the other way.
fn underlined(text: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    lines
        .windows(2)
        .filter(|w| {
            let u = w[1].trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b');
            u.len() >= 3 && (u.bytes().all(|b| b == b'=') || u.bytes().all(|b| b == b'-'))
        })
        .flat_map(|w| markers(w[0]))
        .collect()
}

/// Rows of `buf` whose first visible cell is bold (how a heading renders).
fn bold_rows(buf: &ratatui::buffer::Buffer) -> Vec<String> {
    let w = usize::from(buf.area.width).max(1);
    buf.content
        .chunks(w)
        .filter(|row| {
            row.iter()
                .find(|c| !c.symbol().trim().is_empty())
                .is_some_and(|c| c.modifier.contains(ratatui::style::Modifier::BOLD))
        })
        .map(|row| row.iter().map(|c| c.symbol()).collect())
        .collect()
}

/// How many lines at the tail of a streaming reply may still be in the band
/// at height `vh`; `assert_spilling` checks only the lines above them. The one
/// definition, so the padding below cannot drift from the check (#2807).
fn spill_bound(vh: u16) -> usize {
    2 * usize::from(vh) + HELD_LINES_MAX
}

/// While a reply streams, a line far enough above its tail has spilled: the
/// band keeps its own height plus the Setext hold, and a whole block held
/// back (a table waiting for its end, an HTML block) can fill one more band,
/// so a line two bands up that was never committed means the spill stalled
/// there (#2761 review 7, #2775 review). One band is too tight: `dense`,
/// `spaced`, `pipeless` and `setext_html` legitimately lag past it at vh 4.
///
/// Committed rows are scrollback AND the screen rows above the viewport: the
/// terminal is taller than the viewport, so the newest rows `insert_before`
/// wrote are still on screen there.
///
/// A reply no longer than `spill_bound` checks nothing here, so a corpus has
/// to outgrow the bound to be covered — `padded` sizes itself from it.
fn assert_spilling(r: &mut Run, fed: &str, vh: u16, what: &str) {
    let lines: Vec<&str> = fed.lines().collect();
    let spilled = lines.len().saturating_sub(spill_bound(vh));
    if spilled == 0 {
        return;
    }
    let viewport_top = usize::from(r.term.get_frame().area().y);
    let mut committed = r.scrollback();
    committed.extend(r.screen().into_iter().take(viewport_top));
    let sb = committed.join("\n");
    for m in lines[..spilled].iter().flat_map(|l| markers(l)) {
        assert!(
            sb.contains(m.as_str()),
            "{m} stalled in the band: {what} vh={vh}:\n{sb}"
        );
    }
}

/// No frame may style HTML-block text as a heading, not even one that a
/// later frame repaints — checking only the settled screen would miss it.
fn assert_no_html_heading(r: &Run, what: &str, vh: u16) {
    let bold = [r.term.backend().scrollback(), r.term.backend().buffer()]
        .into_iter()
        .flat_map(bold_rows)
        .collect::<Vec<_>>();
    for t in HTML_TEXT {
        assert!(
            !bold.iter().any(|l| l.contains(t)),
            "HTML text {t:?} styled as a heading mid-stream: {what} vh={vh}:\n{}",
            bold.join("\n")
        );
    }
}

/// Stream `text` in the given deltas, settle, and check the invariants.
fn check(text: &str, deltas: &[&str], vh: u16, what: &str) {
    let mut r = Run::with_rows(80, vh, vh + 3);
    let mut fed = 0usize;
    for d in deltas {
        r.app.append_delta(d, false);
        r.tick();
        fed += d.len();
        assert_no_html_heading(&r, what, vh);
        if d.ends_with('\n') {
            assert_spilling(&mut r, &text[..fed], vh, what);
        }
    }
    r.app.finish_agent_turn(text.to_string(), None);
    r.app.push_system("next note");
    for _ in 0..3 {
        r.tick();
    }
    let all = [r.scrollback(), r.screen()].concat().join("\n");
    let ctx = || format!("{what} vh={vh}:\n{all}");
    if text.contains("| HDRA") {
        assert!(
            !all.contains("| HDRA") && !all.contains("|---|") && !all.contains("| T0"),
            "raw table text: {}",
            ctx()
        );
        assert!(
            all.contains('╭') && all.contains('╰'),
            "not framed: {}",
            ctx()
        );
    } else if !text.contains("--- | ---") {
        assert!(!all.contains('╭'), "framed as a table: {}", ctx());
    }
    if text.contains("--- | ---") {
        assert!(
            !all.contains("HDRA | HDRB") && !all.contains("--- | ---") && !all.contains("T00 |"),
            "raw pipeless table text: {}",
            ctx()
        );
        assert!(
            all.contains('╭') && all.contains('╰'),
            "pipeless table not framed: {}",
            ctx()
        );
    }
    if text.contains("=========") {
        assert!(
            !all.lines().any(|l| {
                // A trailing VT or FF reaches the screen as U+FFFD (`scrub`).
                let t = l.trim_matches(|c: char| c.is_whitespace() || c == '\u{fffd}');
                t == "=========" || t == "---------" || t == RULE
            }),
            "raw setext underline: {}",
            ctx()
        );
    }
    let mut styled = underlined(text);
    // Heading lines `underlined` cannot see: `First S00` is the first line of
    // a two-line heading, and `| Hd S00 |` / `Lead S01` / `Trail S02` sit
    // above `|---|` or carry VT/FF that the plain line split keeps.
    if text.contains("First S00") || text.contains("| Hd S00") {
        styled.extend(["S00", "S01", "S02"].map(String::from));
    }
    let bold = [r.term.backend().scrollback(), r.term.backend().buffer()]
        .into_iter()
        .flat_map(bold_rows)
        .collect::<Vec<_>>();
    for m in &styled {
        assert!(
            bold.iter().any(|l| l.contains(m.as_str())),
            "heading line {m} not styled: {}",
            ctx()
        );
    }
    for t in HTML_TEXT {
        assert!(
            !bold.iter().any(|l| l.contains(t)),
            "HTML text {t:?} styled as a heading: {}",
            ctx()
        );
    }
    for m in markers(text) {
        assert_eq!(
            all.matches(m.as_str()).count(),
            1,
            "{m} not exactly once: {}",
            ctx()
        );
    }
}

/// Every corpus but `setext_ws`: its VT and FF are control characters, which
/// plain output replaces by design (`scrub_str`), so it is not verbatim.
fn corpora() -> [(&'static str, String); 9] {
    [
        ("dense", dense()),
        ("spaced", spaced()),
        ("pipe_prose", pipe_prose()),
        ("setext_dense", setext_dense()),
        ("setext_spaced", setext_spaced()),
        ("setext_review", setext_review()),
        ("pipeless", pipeless()),
        ("pipeless_prose", pipeless_prose()),
        ("setext_html", setext_html()),
    ]
}

// One `#[test]` per corpus for each sweep below: nextest runs them in
// parallel, so no single test carries the whole sweep past CI's per-test
// timeout on slow runners (Windows ran the combined sweep > 120s).
macro_rules! per_corpus {
    ($sweep:ident: $($test:ident => $corpus:ident),+ $(,)?) => {
        $(
            #[test]
            fn $test() {
                $sweep(stringify!($corpus), &$corpus());
            }
        )+
    };
}

per_corpus!(whole_line_and_char_deltas:
    whole_line_and_char_deltas_dense => dense,
    whole_line_and_char_deltas_spaced => spaced,
    whole_line_and_char_deltas_pipe_prose => pipe_prose,
    whole_line_and_char_deltas_setext_dense => setext_dense,
    whole_line_and_char_deltas_setext_spaced => setext_spaced,
    whole_line_and_char_deltas_setext_review => setext_review,
    whole_line_and_char_deltas_pipeless => pipeless,
    whole_line_and_char_deltas_pipeless_prose => pipeless_prose,
    whole_line_and_char_deltas_setext_html => setext_html,
    whole_line_and_char_deltas_setext_ws => setext_ws,
);

fn whole_line_and_char_deltas(name: &str, text: &str) {
    let text = text.to_string();
    {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let chars: Vec<String> = text.chars().map(String::from).collect();
        let chars: Vec<&str> = chars.iter().map(String::as_str).collect();
        for vh in 4..=20 {
            check(&text, &[&text], vh, &format!("{name} whole"));
            check(&text, &lines, vh, &format!("{name} by line"));
        }
        // Per-char streaming is the slow case; the heights where the band is
        // short enough to overflow mid-table are the ones that matter.
        for vh in [4u16, 5, 6, 7, 8, 12, 20] {
            check(&text, &chars, vh, &format!("{name} by char"));
        }
    }
}

// The reply delivered as one head delta ending at each line start, then the
// rest a line at a time: covers "header complete, delimiter not yet" at every
// band fill level. Mid-line splits are the char-by-char case above.
// Sharded by band height as well as corpus: one corpus over every height
// still ran > 120s on the Windows runner. Each shard stays below the
// whole_line_and_char_deltas tests, which pass there.
macro_rules! per_corpus_height {
    ($($corpus:ident: $($test:ident => $heights:expr),+);+ $(;)?) => {
        $($(
            #[test]
            fn $test() {
                every_line_split(stringify!($corpus), &$corpus(), &$heights);
            }
        )+)+
    };
}

per_corpus_height!(
    dense:
        every_line_split_dense_vh4_5 => [4, 5],
        every_line_split_dense_vh6_7 => [6, 7],
        every_line_split_dense_vh8_10 => [8, 10],
        every_line_split_dense_vh14 => [14];
    spaced:
        every_line_split_spaced_vh4_5 => [4, 5],
        every_line_split_spaced_vh6_7 => [6, 7],
        every_line_split_spaced_vh8_10 => [8, 10],
        every_line_split_spaced_vh14 => [14];
    pipe_prose:
        every_line_split_pipe_prose_vh4_5 => [4, 5],
        every_line_split_pipe_prose_vh6_7 => [6, 7],
        every_line_split_pipe_prose_vh8_10 => [8, 10],
        every_line_split_pipe_prose_vh14 => [14];
    setext_dense:
        every_line_split_setext_dense_vh4_5 => [4, 5],
        every_line_split_setext_dense_vh6_7 => [6, 7],
        every_line_split_setext_dense_vh8_10 => [8, 10],
        every_line_split_setext_dense_vh14 => [14];
    setext_spaced:
        every_line_split_setext_spaced_vh4_5 => [4, 5],
        every_line_split_setext_spaced_vh6_7 => [6, 7],
        every_line_split_setext_spaced_vh8_10 => [8, 10],
        every_line_split_setext_spaced_vh14 => [14];
    setext_review:
        every_line_split_setext_review_vh4_5 => [4, 5],
        every_line_split_setext_review_vh6_7 => [6, 7],
        every_line_split_setext_review_vh8_10 => [8, 10],
        every_line_split_setext_review_vh14 => [14];
    pipeless:
        every_line_split_pipeless_vh4_5 => [4, 5],
        every_line_split_pipeless_vh6_7 => [6, 7],
        every_line_split_pipeless_vh8_10 => [8, 10],
        every_line_split_pipeless_vh14 => [14];
    pipeless_prose:
        every_line_split_pipeless_prose_vh4_5 => [4, 5],
        every_line_split_pipeless_prose_vh6_7 => [6, 7],
        every_line_split_pipeless_prose_vh8_10 => [8, 10],
        every_line_split_pipeless_prose_vh14 => [14];
    setext_html:
        every_line_split_setext_html_vh4_5 => [4, 5],
        every_line_split_setext_html_vh6_7 => [6, 7],
        every_line_split_setext_html_vh8_10 => [8, 10],
        every_line_split_setext_html_vh14 => [14];
    setext_ws:
        every_line_split_setext_ws_vh4_5 => [4, 5],
        every_line_split_setext_ws_vh6_7 => [6, 7],
        every_line_split_setext_ws_vh8_10 => [8, 10],
        every_line_split_setext_ws_vh14 => [14];
);

fn every_line_split(name: &str, text: &str, heights: &[u16]) {
    let text = text.to_string();
    {
        let starts: Vec<usize> = text.match_indices('\n').map(|(i, _)| i + 1).collect();
        for &vh in heights {
            for &k in &starts {
                let (head, tail) = text.split_at(k);
                let mut deltas = vec![head];
                deltas.extend(tail.split_inclusive('\n'));
                check(&text, &deltas, vh, &format!("{name} split@{k}"));
            }
        }
    }
}

/// Stream the first `k` bytes of `text`, then end the turn with `end`.
fn interrupted(text: &str, k: usize, vh: u16, end: impl Fn(&mut Run)) -> String {
    let mut r = Run::with_rows(80, vh, vh + 3);
    for d in text[..k].split_inclusive('\n') {
        r.app.append_delta(d, false);
        r.tick();
    }
    end(&mut r);
    for _ in 0..3 {
        r.tick();
    }
    [r.scrollback(), r.screen()].concat().join("\n")
}

/// `confirmed`: the delimiter had arrived, so the lines are a table. Before
/// that, a lone `| HDRA | HDRB |` is prose and correctly settles as text.
fn assert_clean(all: &str, confirmed: bool, ctx: &str) {
    if confirmed {
        assert!(
            !all.contains("| HDRA") && !all.contains("|---|") && !all.contains("| T0"),
            "raw table text: {ctx}:\n{all}"
        );
    }
    for m in ["P00", "P09", "HDRA", "T00"] {
        assert!(all.matches(m).count() <= 1, "{m} duplicated: {ctx}:\n{all}");
    }
}

/// Esc mid-table: whatever streamed settles drawn, never raw, never twice.
#[test]
fn esc_mid_table_settles_drawn() {
    let text = dense();
    let starts: Vec<usize> = text.match_indices('\n').map(|(i, _)| i + 1).collect();
    for vh in [4u16, 6, 8, 12] {
        for &k in &starts {
            let all = interrupted(&text, k, vh, |r| {
                r.app.finish_partial();
                r.app.push_system("cancelled");
            });
            let ctx = format!("esc@{k} vh={vh}");
            let confirmed = text[..k].contains("|---|");
            assert_clean(&all, confirmed, &ctx);
            if confirmed {
                assert!(all.contains('╭'), "not framed: {ctx}:\n{all}");
            }
        }
    }
}

/// A failed turn drops its unsettled tail; what already reached scrollback
/// must still be clean.
#[test]
fn error_mid_table_leaves_scrollback_clean() {
    let text = dense();
    let starts: Vec<usize> = text.match_indices('\n').map(|(i, _)| i + 1).collect();
    for vh in [4u16, 6, 8, 12] {
        for &k in &starts {
            let all = interrupted(&text, k, vh, |r| r.app.fail_turn("boom"));
            let confirmed = text[..k].contains("|---|");
            assert_clean(&all, confirmed, &format!("error@{k} vh={vh}"));
        }
    }
}

/// `--plain` and piped output print deltas through `scrub_str` only — no
/// table detection, no holdback. A table reply must come out byte-for-byte.
#[test]
fn plain_output_is_the_reply_verbatim() {
    use crate::cmd::agent::cli::scrub::scrub_str;
    for (_, text) in corpora() {
        let out: String = text
            .split_inclusive('\n')
            .map(|d| scrub_str(d).into_owned())
            .collect();
        assert_eq!(out, text);
    }
}

/// Whole-PR review on #2761: `| Hd |<NBSP>` / `|---|` / `===` is a Setext
/// heading to the renderer, but table detection trimmed the NBSP and saw a
/// table that only a blank line closes. The spill checks tables first, so
/// with no blank line after it every line piled up in the band.
///
/// The lines after it are list items, which no holdback keeps, so a stall
/// here can only be the table detection's. (A run of plain text lines is
/// held too, but only its last `HELD_LINES_MAX` lines — see
/// `long_paragraph_spills_while_it_streams`.)
#[test]
fn review7_unicode_space_pipe_heading_does_not_stall_the_spill() {
    let mut text = String::new();
    for i in 0..6 {
        text.push_str(&format!("Para P{i:02} line.\n\n"));
    }
    text.push_str("| Hd S00 |\u{a0}\n|---|\n=========\n");
    for i in 0..12 {
        text.push_str(&format!("- Body B{i:02} line.\n"));
    }
    let vh = 8;
    let mut r = Run::with_rows(80, vh, vh + 3);
    for line in text.split_inclusive('\n') {
        r.app.append_delta(line, false);
        r.tick();
    }
    let sb = r.scrollback().join("\n");
    assert!(
        sb.contains("S00") && sb.contains("B00"),
        "spill stalled:\n{sb}"
    );
    r.app.finish_agent_turn(text.clone(), None);
    r.app.push_system("next note");
    for _ in 0..3 {
        r.tick();
    }
    let all = [r.scrollback(), r.screen()].concat().join("\n");
    assert!(
        !all.lines().any(|l| l.trim() == "========="),
        "raw underline:\n{all}"
    );
    for m in markers(&text) {
        assert_eq!(all.matches(m.as_str()).count(), 1, "{m} not once:\n{all}");
    }
}

/// Review on #2775: the Setext hold kept every line of a paragraph that had
/// not ended in the band, so a long paragraph with no blank line piled up
/// there for as long as it streamed. The hold is now bounded: the oldest
/// lines spill while it streams, and an underline at the end still never
/// lands raw.
#[test]
fn long_paragraph_spills_while_it_streams() {
    let mut para = String::new();
    for i in 0..24 {
        para.push_str(&format!("Long L{i:02} line.\n"));
    }
    for vh in 4..=20u16 {
        let mut r = Run::with_rows(80, vh, vh + 3);
        for line in para.split_inclusive('\n') {
            r.app.append_delta(line, false);
            r.tick();
        }
        let sb = r.scrollback().join("\n");
        // Everything but the held tail and a band's worth of lines is gone.
        let spilled = 24 - usize::from(vh) - HELD_LINES_MAX;
        for i in 0..spilled.min(24) {
            assert!(
                sb.contains(&format!("L{i:02}")),
                "L{i:02} stalled vh={vh}:\n{sb}"
            );
        }
    }
    // Ending in an underline: no raw `===`, every line exactly once.
    let text = format!("{para}=========\nTail Z00 line.\n");
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let chars: Vec<String> = text.chars().map(String::from).collect();
    let chars: Vec<&str> = chars.iter().map(String::as_str).collect();
    for vh in 4..=20 {
        check(&text, &lines, vh, "long heading by line");
    }
    for vh in [4u16, 6, 8, 12] {
        check(&text, &chars, vh, "long heading by char");
    }
}

/// Tallest band height the sweeps above use.
const VH_MAX: u16 = 20;

/// The corpus followed by enough plain paragraphs (marker letter `K`,
/// unused by any corpus) that, even at `VH_MAX`, every corpus line lies past the `assert_spilling` bound. The corpora are
/// sized for the band, not for that bound, so on their own most heights
/// check no marker at all (#2807).
fn padded(text: &str) -> String {
    let pad = spill_bound(VH_MAX);
    let mut out = format!("{}\n", text.trim_end_matches('\n'));
    for i in 0..pad.div_ceil(2) {
        out.push_str(&format!("\nPad K{i:02} line.\n"));
    }
    out
}

/// Every corpus, padded, by whole reply and by line at every height: each
/// corpus marker must reach scrollback. By-char and every-split stay on the
/// unpadded corpora above — padding them would blow the Windows time budget.
fn spill_reaches_every_height(name: &str, text: &str) {
    let corpus_lines = text.trim_end_matches('\n').lines().count();
    let text = padded(text);
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    for vh in 4..=VH_MAX {
        // Without this the sweep passes vacuously the day the bound outgrows
        // the padding — which is how #2807 went unnoticed.
        let checked = text.lines().count().saturating_sub(spill_bound(vh));
        assert!(
            checked >= corpus_lines,
            "{name} vh={vh}: only {checked} of {corpus_lines} corpus lines are checked"
        );
        check(&text, &[&text], vh, &format!("{name} padded whole"));
        check(&text, &lines, vh, &format!("{name} padded by line"));
    }
}

per_corpus!(spill_reaches_every_height:
    spill_reaches_every_height_dense => dense,
    spill_reaches_every_height_spaced => spaced,
    spill_reaches_every_height_pipe_prose => pipe_prose,
    spill_reaches_every_height_setext_dense => setext_dense,
    spill_reaches_every_height_setext_spaced => setext_spaced,
    spill_reaches_every_height_setext_review => setext_review,
    spill_reaches_every_height_pipeless => pipeless,
    spill_reaches_every_height_pipeless_prose => pipeless_prose,
    spill_reaches_every_height_setext_html => setext_html,
    spill_reaches_every_height_setext_ws => setext_ws,
);
