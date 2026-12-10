//! Setext headings in a still-streaming reply (#2749).
//!
//! A Setext heading is only known to be one when the line AFTER its text
//! arrives: `Title` followed by `=====` (or `-----`) is a heading, followed
//! by anything else it is a paragraph line. Committed raw to scrollback
//! before that, the text sat there as prose and its underline landed raw
//! behind it — `===` as text, `---` as a thematic break.
//!
//! An underline turns the whole paragraph above it into the heading, so a
//! raw commit never carries any line of a paragraph that has not ended yet,
//! and a heading, once its underline completes, is committed whole and
//! rendered — the same rule as the pipe-table holdback in `stream_body`.
//! The hold is bounded by [`HELD_LINES_MAX`]: of a paragraph that has not
//! ended, only its last few lines stay in the band, so a long paragraph with
//! no blank line in it still spills as it streams instead of piling up in
//! the band (#2775 review). The cost: when an underline closes a paragraph
//! longer than that, the lines already in scrollback stay prose and only the
//! held lines go up as the heading — where the renderer would style the whole
//! paragraph. A heading that long is not one a reader meant.
//!
//! The scan is deliberately conservative: a line counts as paragraph text
//! only when nothing about it could open another block (list item, quote,
//! table header or row, HTML block, thematic break, indented code). Missing a
//! heading costs only the old raw rendering; inventing one would cut a block
//! in two.

use super::fence::FenceState;
use super::stream_body::is_atx_heading;

/// What one line of a reply is, as far as Setext headings care.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A line of an open paragraph that an underline could turn into a
    /// heading.
    Text,
    /// The underline that closes the paragraph above it as a heading.
    Underline,
    /// Anything else: blank, fence, heading, list, quote, table, code.
    Other,
}

/// Indentation, and the only gaps a thematic break allows: CommonMark
/// indents with space and tab (§2.1, pulldown-cmark's `scan_hrule`). A
/// leading VT or FF is not indent, so the line it opens is text (#2761
/// review: `title` / `<VT>***` / `===` is a heading).
const MD_INDENT: [char; 2] = [' ', '\t'];

/// What a blank line holds: indent and the line ending. A line of VT or FF
/// is paragraph text to the renderer, not a blank line.
const MD_BLANK: [char; 4] = [' ', '\t', '\n', '\r'];

/// Trailing whitespace the renderer skips after an underline or a table
/// cell (pulldown-cmark's own `is_ascii_whitespace`, `\t..=\r` and space,
/// which unlike Rust's has VT): [`MD_BLANK`] plus VT and FF. Never Unicode
/// spaces such as U+00A0, which to the renderer are text — a line of them
/// is not blank and a `|` before one still splits a table row.
pub(super) const MD_SPACE: [char; 6] = [' ', '\t', '\n', '\x0b', '\x0c', '\r'];

/// Most complete lines of one undecided paragraph a raw commit holds back.
/// Enough for a heading of a few wrapped lines (`first` / `second` / `===`);
/// past it the oldest lines commit as prose, so the hold cannot stall a long
/// paragraph in the band.
pub(super) const HELD_LINES_MAX: usize = 3;

/// `s` without its indent ([`MD_INDENT`]) or trailing [`MD_SPACE`].
fn md_trim(s: &str) -> &str {
    s.trim_start_matches(MD_INDENT).trim_end_matches(MD_SPACE)
}

/// Whether `line` is blank to the renderer: only [`MD_BLANK`].
pub(super) fn is_blank(line: &str) -> bool {
    line.trim_matches(MD_BLANK).is_empty()
}

/// Whether `line` is a Setext underline (CommonMark §4.3): up to three
/// spaces of indent, a run of only `=` or only `-`, then optional trailing
/// whitespace. Only meaningful directly under a paragraph line.
fn is_underline(line: &str) -> bool {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return false;
    }
    let t = &line[indent..];
    let Some(c) = t.bytes().next().filter(|&b| b == b'=' || b == b'-') else {
        return false;
    };
    let run = t.bytes().take_while(|&b| b == c).count();
    md_trim(&t[run..]).is_empty()
}

/// Whether `line` is a thematic break (CommonMark §4.1): three or more of
/// one of `-`, `*`, `_`, spaces allowed between, up to three spaces of indent.
pub(super) fn is_thematic_break(line: &str) -> bool {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    let t = line.trim_matches(MD_BLANK);
    let Some(first) = t.bytes().next().filter(|b| matches!(b, b'-' | b'*' | b'_')) else {
        return false;
    };
    indent <= 3
        && t.bytes().all(|b| b == first || b == b' ' || b == b'\t')
        && t.bytes().filter(|&b| b == first).count() >= 3
}

/// Tag names that open an HTML block of type 1 (raw text: no blank line
/// ends it) — CommonMark §4.6.
const HTML_RAW_TAGS: &[&str] = &["pre", "script", "style", "textarea"];

/// Tag names that open an HTML block of type 6, which may interrupt a
/// paragraph — CommonMark §4.6. Space-separated.
const HTML_BLOCK_TAGS: &str = "\
    address article aside base basefont blockquote body caption center \
    col colgroup dd details dialog dir div dl dt fieldset figcaption \
    figure footer form frame frameset h1 h2 h3 h4 h5 h6 head header hr \
    html iframe legend li link main menu menuitem nav noframes ol \
    optgroup option p param search section summary table tbody td tfoot \
    th thead title tr track ul";

/// End tags that close an HTML block of type 1. The renderer matches them
/// case-sensitively (pulldown-cmark 0.12: `<PRE>` … `</PRE>` stays open,
/// unlike CommonMark), so they are lowercase only.
const HTML_RAW_ENDS: &[&str] = &["</pre>", "</script>", "</style>", "</textarea>"];

/// How an open HTML block ends (CommonMark §4.6). Every line until then,
/// a thematic break or ATX heading included, is HTML text to the renderer,
/// so nothing in the block may become a heading (#2761 review).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Html {
    /// Types 1–5: on the first line holding one of these, that line
    /// included — a blank line does not end them.
    Marker(&'static [&'static str]),
    /// Type 6: before the first blank line. Matched exactly, so a fence
    /// line inside it is HTML text, not a fence.
    Blank,
    /// Type 7, matched by a superset: before the first blank line, with
    /// fences still tracked. If the line was prose after all, that only
    /// hides a heading; skipping a real fence could invent one.
    Loose,
}

impl Html {
    /// Whether `line`, already inside this block, is where it ends.
    fn ends_at(self, line: &str) -> bool {
        match self {
            Html::Marker(ends) => ends.iter().any(|e| line.contains(e)),
            // Blank to the renderer here is ASCII whitespace, VT included.
            Html::Blank | Html::Loose => md_trim(line).is_empty(),
        }
    }
}

/// The HTML block `t` (a line, indent and trailing whitespace already
/// trimmed) opens, if any (CommonMark §4.6). Types 1–6 are matched exactly;
/// type 7 (any single complete tag on its line, which cannot interrupt a
/// paragraph) by a superset: a tag name and a line ending in `>`. Erring
/// that way only misses a heading. `<https://…>` (an autolink) and
/// `<b>x</b> y` (inline HTML) are paragraph text.
fn html_start(t: &str, in_para: bool) -> Option<Html> {
    let r = t.strip_prefix('<')?;
    if r.starts_with("!--") {
        return Some(Html::Marker(&["-->"]));
    }
    if r.starts_with('?') {
        return Some(Html::Marker(&["?>"]));
    }
    if r.starts_with("![CDATA[") {
        return Some(Html::Marker(&["]]>"]));
    }
    if r.strip_prefix('!')
        .and_then(|d| d.bytes().next())
        .is_some_and(|b| b.is_ascii_alphabetic())
    {
        return Some(Html::Marker(&[">"]));
    }
    let closing = r.starts_with('/');
    let r = r.strip_prefix('/').unwrap_or(r);
    if !r.bytes().next().is_some_and(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let len = r
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
        .count();
    let after = &r[len..];
    if !(after.is_empty() || after.starts_with([' ', '\t', '>']) || after.starts_with("/>")) {
        return None;
    }
    let name = r[..len].to_ascii_lowercase();
    if !closing && HTML_RAW_TAGS.contains(&name.as_str()) {
        Some(Html::Marker(HTML_RAW_ENDS))
    } else if HTML_BLOCK_TAGS.split_ascii_whitespace().any(|b| b == name) {
        Some(Html::Blank)
    } else {
        (!in_para && t.ends_with('>')).then_some(Html::Loose)
    }
}

/// The HTML block `line` opens, if any: only up to three spaces of indent
/// (four is indented code), and a type-1–5 block that ends on its own
/// opening line (`<!-- c -->`, `<pre>x</pre>`) leaves nothing open.
fn html_opens(line: &str, in_para: bool) -> Option<Option<Html>> {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return None;
    }
    let t = md_trim(line);
    let html = html_start(t, in_para)?;
    // Its own `<` never ends a type-1–5 block, so look past it.
    let rest = &t[1..];
    let open = !matches!(html, Html::Marker(_)) || !html.ends_at(rest);
    Some(open.then_some(html))
}

/// An HTML block open across lines, for scans other than `classify` (the
/// table holdback): the same start and end rules, so a `|` line inside one
/// is HTML text to the renderer, never a table (#2775 review).
#[derive(Debug, Default)]
pub(super) struct HtmlBlock(Option<Html>);

impl HtmlBlock {
    /// Whether a block is open after the lines seen so far.
    pub(super) fn is_open(&self) -> bool {
        self.0.is_some()
    }

    /// Whether `line` is text of the block already open, ending it when it
    /// is the last line; a type-7 block yields to a fence as in `classify`.
    pub(super) fn holds(&mut self, line: &str, fence: &mut FenceState) -> bool {
        let Some(h) = self.0.filter(|&h| h != Html::Loose || !fence.inside()) else {
            return false;
        };
        if h == Html::Loose {
            fence.step(line);
        }
        if h.ends_at(line) {
            self.0 = None;
        }
        true
    }

    /// Whether `line` opens an HTML block, which stays open unless it ends
    /// on that same line.
    pub(super) fn opens(&mut self, line: &str, in_para: bool) -> bool {
        html_opens(line, in_para)
            .map(|open| self.0 = open)
            .is_some()
    }
}

/// Whether `line` opens an HTML block that may interrupt a paragraph or a
/// table (types 1–6) — pulldown-cmark ends the table before it.
pub(super) fn html_interrupts(line: &str) -> bool {
    html_opens(line, true).is_some()
}

/// Cells in a table header as the renderer counts them (pulldown-cmark's
/// `count_header_cols`): a `|` right after a `\` never splits, however many
/// backslashes run before it, and a leading or trailing `|` closes no cell.
/// `None` when no `|` splits the line: it cannot head a table.
pub(super) fn header_cells(line: &str) -> Option<usize> {
    let t = md_trim(line);
    let b = t.as_bytes();
    let pipes: Vec<usize> = (0..b.len())
        .filter(|&i| b[i] == b'|' && (i == 0 || b[i - 1] != b'\\'))
        .collect();
    let (&first, &last) = (pipes.first()?, pipes.last()?);
    Some(pipes.len() + 1 - usize::from(first == 0) - usize::from(last + 1 == t.len()))
}

/// Cells in a table delimiter row as the renderer scans it (pulldown-cmark's
/// `scan_table_head`): up to three spaces of indent, then only space, `:`,
/// `-` and `|`, with a `-` in every cell a `|` closes, at least one `|` and
/// one `-`. A bare `---` has no `|` and stays an underline or a break.
fn delimiter_cells(line: &str) -> Option<usize> {
    let body = line.trim_end_matches(['\n', '\r']);
    let indent = body.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return None;
    }
    let t = &body[indent..];
    let mut pipe = t.starts_with('|');
    let t = t.strip_prefix('|').unwrap_or(t);
    let (mut cells, mut hyphen, mut hyphen_in_cell, mut open) = (0, false, false, false);
    for b in t.bytes() {
        match b {
            b' ' => {}
            b':' => open = true,
            b'-' => (open, hyphen, hyphen_in_cell) = (true, true, true),
            b'|' if hyphen_in_cell => {
                (cells, pipe, hyphen_in_cell, open) = (cells + 1, true, false, false);
            }
            _ => return None,
        }
    }
    (pipe && hyphen).then_some(cells + usize::from(open))
}

/// Whether `line` is a table delimiter row under `header`, as the renderer
/// decides (#2761 reviews): the header is a paragraph's first line or opens
/// with `|` (only then may a table start there), and both rows have the
/// same number of cells. Anything else is paragraph text.
pub(super) fn is_delimiter_row(line: &str, header: &str, header_first: bool) -> bool {
    (header_first || header.trim_start_matches(MD_INDENT).starts_with('|'))
        && header_cells(header).is_some_and(|h| delimiter_cells(line) == Some(h))
}

/// Whether `line` can only be paragraph text: it opens no other block.
/// `in_para` decides indented lines — inside a paragraph they continue it,
/// outside one they are indented code.
pub(super) fn is_text(line: &str, in_para: bool) -> bool {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 && !in_para {
        return false;
    }
    let t = md_trim(line);
    let Some(first) = t.bytes().next() else {
        // Only VT or FF left (`classify` took blank lines): the renderer
        // reads that as a continuation line inside a paragraph (#2761
        // review: `a` / `<VT>` / `===` is a heading).
        return in_para && !is_blank(line);
    };
    // A `|` line is text until a delimiter row turns it into a table header
    // (see `classify`); a `<` line only when it opens no HTML block.
    if matches!(first, b'>' | b'\t') || html_start(t, in_para).is_some() {
        return false;
    }
    // Inside a paragraph a list item only starts a list when it is not empty
    // and, if ordered, starts at 1 (CommonMark §5.2); otherwise the line
    // continues the paragraph (#2761 review: `first` / `2. item` / `===`).
    // Bullet list item: a marker followed by whitespace or nothing.
    if matches!(first, b'-' | b'*' | b'+')
        && t[1..]
            .bytes()
            .next()
            .is_none_or(|b| b == b' ' || b == b'\t')
        && !(in_para && t.len() == 1)
    {
        return false;
    }
    if is_thematic_break(line) {
        return false;
    }
    // Ordered list item: 1–9 digits, `.` or `)`, then whitespace or nothing.
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    let ordered_item = (1..=9).contains(&digits)
        && matches!(t.as_bytes().get(digits), Some(b'.' | b')'))
        && t[digits + 1..]
            .bytes()
            .next()
            .is_none_or(|b| b == b' ' || b == b'\t');
    // `01.` parses to 1 too; a value that does not parse is taken as a list.
    let interrupts = t[..digits].parse::<u32>().is_ok_and(|n| n == 1) && t.len() > digits + 1;
    !(ordered_item && (!in_para || interrupts))
}

/// Every line of `text` with its start offset and [`Kind`].
fn classify(text: &str) -> Vec<(usize, &str, Kind)> {
    let mut out: Vec<(usize, &str, Kind)> = Vec::new();
    let mut fence = FenceState::default();
    // A paragraph of text lines is open (an underline would close it).
    let mut in_para = false;
    // Text lines in the open paragraph so far.
    let mut para_lines = 0usize;
    // The current block holds something other than text (a list, a quote, a
    // table), so nothing in it may become a heading until a blank line.
    let mut tainted = false;
    // An open HTML block, and how it ends.
    let mut html: Option<Html> = None;
    let mut at = 0usize;
    for line in text.split_inclusive('\n') {
        let kind = if let Some(h) = html.filter(|&h| h != Html::Loose || !fence.inside()) {
            // HTML text, up to and including the line that ends the block;
            // a type-7 one also yields to a fence (see `Html::Loose`).
            if h == Html::Loose {
                fence.step(line);
            }
            if h.ends_at(line) {
                html = None;
                tainted = false;
            }
            in_para = false;
            Kind::Other
        } else if fence.step(line) || fence.inside() {
            in_para = false;
            tainted = false;
            Kind::Other
        } else if in_para && is_underline(line) {
            in_para = false;
            Kind::Underline
        } else if in_para
            && let Some(&(_, header, _)) = out.last()
            && is_delimiter_row(line, header, para_lines == 1)
        {
            // A table: the line above was its header, not paragraph text,
            // and nothing in the table may become a heading (#2761 review).
            if in_para && let Some(prev) = out.last_mut() {
                prev.2 = Kind::Other;
            }
            in_para = false;
            tainted = true;
            Kind::Other
        } else if is_blank(line)
            // Outside a paragraph a line of VT or FF opens nothing: blank.
            || (!in_para && md_trim(line).is_empty())
            || is_atx_heading(line) || is_thematic_break(line)
        {
            // A thematic break, like a heading, is a whole block on one line.
            in_para = false;
            tainted = false;
            Kind::Other
        } else if let Some(open) = html_opens(line, in_para) {
            // Types 1–6 interrupt a paragraph, a list or a table alike.
            // One that ends on its own line leaves the next to start afresh.
            html = open;
            in_para = false;
            tainted = open.is_some();
            Kind::Other
        } else if !tainted && is_text(line, in_para) {
            para_lines = if in_para { para_lines + 1 } else { 1 };
            in_para = true;
            Kind::Text
        } else {
            in_para = false;
            tainted = true;
            Kind::Other
        };
        out.push((at, line, kind));
        at += line.len();
    }
    out
}

/// One Setext heading in a reply's source, as byte offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Setext {
    /// Start of the heading's first text line (a heading may span several).
    pub start: usize,
    /// Start of the underline.
    pub underline: usize,
    /// One past the underline.
    pub end: usize,
    /// Whether the underline is newline-terminated. One still arriving
    /// could yet grow into text (`==x`), so nothing may be committed past it.
    pub complete: bool,
}

/// Every Setext heading in `text` whose underline has started arriving.
pub(super) fn headings(text: &str) -> Vec<Setext> {
    let lines = classify(text);
    let mut out = Vec::new();
    for (i, &(at, line, kind)) in lines.iter().enumerate() {
        if kind != Kind::Underline {
            continue;
        }
        // An underline only follows text, so `i >= 1`; walk up the paragraph.
        let mut j = i - 1;
        while j > 0 && lines[j - 1].2 == Kind::Text {
            j -= 1;
        }
        out.push(Setext {
            start: lines[j].0,
            underline: at,
            end: at + line.len(),
            complete: line.ends_with('\n'),
        });
    }
    out
}

/// Offsets where a complete Setext heading opens or ends. Both are clean
/// commit points: the text above the heading's first line always ended a
/// block (blank line, fence, heading, or the start of the reply), and the
/// line after its underline always starts one.
pub(super) fn cuts(text: &str) -> impl Iterator<Item = usize> {
    headings(text)
        .into_iter()
        .filter(|h| h.complete)
        .flat_map(|h| [h.start, h.end])
}

/// The Setext heading of `text` that opens at `at`, offsets relative to
/// `at`. Classified over the whole of `text`, not the tail from `at`: a tail
/// cut inside an HTML block no longer knows it is in one, and its
/// `text` / `===` would read as a heading the renderer never draws.
pub(super) fn leading(text: &str, at: usize) -> Option<Setext> {
    headings(text)
        .into_iter()
        .find(|h| h.start == at)
        .map(|h| Setext {
            start: 0,
            underline: h.underline - at,
            end: h.end - at,
            complete: h.complete,
        })
}

/// Whether `at` is a clean commit point because of a complete Setext
/// heading: its start, its end, or the start of any of its text lines.
/// Rendered from a text line on, the rest of the heading is still a heading
/// — what a raw commit that stopped above the underline needs, so the rest
/// goes up styled rather than latched raw. The underline's own start is
/// never one: alone, `===` is a paragraph.
pub(super) fn is_cut(text: &str, at: usize) -> bool {
    headings(text)
        .into_iter()
        .any(|h| h.complete && h.start <= at && at <= h.end && at != h.underline)
}

/// `end` of a raw commit starting at `from`, pulled back so it never carries
/// any line of a paragraph that is, or could still become, a Setext heading.
/// An underline turns the WHOLE paragraph above it into the heading, so a
/// line of it already committed raw would stay prose in scrollback.
///
/// It stops above the paragraph (or at `from`, if the paragraph began in an
/// earlier commit) when the commit's last line is paragraph text and the
/// paragraph is undecided — the line after its text has not completed — or
/// is decided a heading. Once that line completes as anything else the
/// paragraph is prose and commits as before; a heading goes up whole and
/// rendered (`leading`). Only the paragraph's last [`HELD_LINES_MAX`]
/// complete lines are held: the ones above them commit as prose, so a long
/// paragraph keeps spilling while it streams.
pub(super) fn raw_end(text: &str, from: usize, end: usize) -> usize {
    let lines = classify(text);
    // First line of the paragraph holding text line `i`.
    let para_start = |i: usize| {
        let mut s = i;
        while s > 0 && lines[s - 1].2 == Kind::Text {
            s -= 1;
        }
        lines[s].0
    };
    let mut end = end;
    // A commit carrying an underline stops above its whole paragraph.
    if let Some(u) = lines
        .iter()
        .position(|&(at, _, k)| k == Kind::Underline && at >= from && at < end)
    {
        end = para_start(u - 1).clamp(from, end);
    }
    let Some(i) = lines.iter().position(|&(at, l, _)| at + l.len() == end) else {
        return end;
    };
    if lines[i].2 != Kind::Text {
        return end;
    }
    // Past the paragraph's complete text lines: the line that decides it.
    let mut next = i + 1;
    while lines
        .get(next)
        .is_some_and(|&(_, l, k)| k == Kind::Text && l.ends_with('\n'))
    {
        next += 1;
    }
    let prose = lines
        .get(next)
        .is_some_and(|&(_, l, k)| l.ends_with('\n') && k != Kind::Underline);
    if prose {
        end
    } else {
        let newest = lines[next.saturating_sub(HELD_LINES_MAX)].0;
        para_start(i).max(newest).clamp(from, end)
    }
}

#[cfg(test)]
#[path = "setext_tests.rs"]
mod tests;
