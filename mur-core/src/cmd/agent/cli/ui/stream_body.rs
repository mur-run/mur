//! Pipe tables in a still-streaming reply: detection, live rendering, and the
//! rule that a table is never torn on its way to scrollback.
//!
//! A table is the one markdown block that cannot render incrementally: a new
//! row can widen a column and reshape every row above it. So a table must not
//! be committed to native scrollback (which cannot be redrawn) until it has
//! closed. Until then it stays in the live band, drawn as a table from its
//! complete rows only, with its header pinned when it outgrows the band.
//!
//! Detection is deliberately conservative — the same rule as Codex CLI's table
//! holdback: a line opening with `|`, directly followed by a complete delimiter
//! row with the same number of cells. A lone line containing `|` is prose.

use ratatui::text::{Line, Span};

use super::super::markdown;
use super::band::{is_block_boundary, next_boundary_after};
use super::fence::{FenceState, opener};
use super::message::{indent_wrapped, raw_body_lines};
use super::setext::{self, HtmlBlock, MD_SPACE, html_interrupts, is_delimiter_row};

/// Whether `line` is an ATX heading (CommonMark §4.2): up to three spaces of
/// indent, a run of 1–6 `#`, then whitespace or the end of the line — the
/// renderer's ASCII whitespace, so VT and FF too (#2761 review). Anything
/// else — `#hashtag`, `#123`, `####### seven` — is ordinary text, and inside a
/// table GFM reads it as one more row rather than an interruption.
pub(super) fn is_atx_heading(line: &str) -> bool {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return false;
    }
    let t = &line[indent..];
    let hashes = t.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes)
        && t[hashes..]
            .bytes()
            .next()
            .is_none_or(|b| MD_SPACE.contains(&char::from(b)))
}

/// The most leading spaces a line can carry and still open a block; four or
/// more make it indented code (CommonMark).
const MAX_BLOCK_INDENT: usize = 3;

/// Whether `line` is a run of `#` still arriving with nothing after it yet.
/// The next byte decides between `# h` (a heading) and `#hashtag` (text), so
/// until it lands the line must neither close a table nor count as a row.
fn heading_undecided(line: &str) -> bool {
    let t = line.trim_start_matches(' ');
    // Four or more spaces of indent can never be a heading, so it is decided.
    line.len() - t.len() <= MAX_BLOCK_INDENT
        && !line.ends_with('\n')
        && (1..=6).contains(&t.len())
        && t.bytes().all(|b| b == b'#')
}

/// One confirmed pipe table in a reply's source, as byte offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TableSpan {
    /// Start of the header row.
    pub start: usize,
    /// One past the last COMPLETE (newline-terminated) row.
    pub rows_end: usize,
    /// Whether the table has ended (a blank line, fence or heading followed
    /// it). An open table is still receiving rows.
    pub closed: bool,
    /// Where the next block starts once the table is closed: past the blank
    /// line that ended it, or `rows_end` when a fence or heading did.
    pub end: usize,
}

/// Cells of a pipe-table row as the renderer counts them
/// ([`setext::header_cells`]: an escaped `\|` never splits), or `None` when
/// the line does not open with `|` after at most three spaces of indent
/// (four is an indented code block).
///
/// Whitespace is the renderer's, never Rust's `trim`: a `|` followed by a
/// U+00A0 does not end the row, so `| a |<NBSP>` has two cells.
fn pipe_cells(line: &str) -> Option<usize> {
    let lead = line.bytes().take_while(|&b| b == b' ').count();
    if lead > MAX_BLOCK_INDENT || !line[lead..].starts_with('|') {
        return None;
    }
    setext::header_cells(line)
}

/// Whether a table row is blank, ending the table: only the renderer's ASCII
/// whitespace counts, so a row of NBSP is one more row (#2761 review).
fn is_blank_row(row: &str) -> bool {
    row.trim_matches(MD_SPACE).is_empty()
}

/// Whether `delim` confirms `header` as a table head: both open with `|`
/// (the holdback's own rule, see the module doc) and `delim` is a delimiter
/// row with as many cells, both counted as the renderer counts them
/// (`setext::is_delimiter_row`). Trimming Unicode spaces here once saw a
/// table the renderer drew as a heading (#2761 review).
fn confirms(header: &str, delim: &str) -> bool {
    let piped = |l: &str| l.trim_start_matches(' ').starts_with('|');
    // A header indented four or more spaces is indented code to the
    // renderer, never a table header (#2775 review).
    let indent = header.len() - header.trim_start_matches(' ').len();
    indent <= MAX_BLOCK_INDENT
        && piped(header)
        && piped(delim)
        && is_delimiter_row(delim, header, true)
}

/// Every confirmed table in `text`, in order. Fenced code and HTML blocks
/// are skipped, so a table pasted inside either stays code or HTML text.
pub(super) fn table_spans(text: &str) -> Vec<TableSpan> {
    let lines: Vec<(usize, &str)> = text
        .split_inclusive('\n')
        .scan(0usize, |off, l| {
            let at = *off;
            *off += l.len();
            Some((at, l))
        })
        .collect();
    let mut out = Vec::new();
    let mut fence = FenceState::default();
    let mut html = HtmlBlock::default();
    // A paragraph is open above `line`: a type-7 HTML line cannot open there.
    let mut in_para = false;
    let mut i = 0;
    while i < lines.len() {
        let (at, line) = lines[i];
        if html.holds(line, &mut fence)
            || fence.step(line)
            || fence.inside()
            || html.opens(line, in_para)
        {
            in_para = false;
            i += 1;
            continue;
        }
        let confirmed = line.ends_with('\n')
            && lines
                .get(i + 1)
                .is_some_and(|(_, d)| d.ends_with('\n') && confirms(line, d));
        if !confirmed {
            in_para = !is_blank_row(line) && !is_atx_heading(line);
            i += 1;
            continue;
        }
        let header_cells = pipe_cells(line).unwrap_or(0);
        let mut j = i + 2;
        let mut rows_end = lines[i + 1].0 + lines[i + 1].1.len();
        let mut closed = false;
        let mut end = rows_end;
        while let Some(&(row_at, row)) = lines.get(j) {
            if heading_undecided(row) {
                break;
            }
            let interrupts = opener(row).is_some()
                || is_atx_heading(row)
                // Only a complete line: `<div` may yet become `<divx>`.
                || (row.ends_with('\n') && html_interrupts(row));
            if is_blank_row(row) || interrupts {
                // A blank line still being typed is not an end yet; a fence,
                // a heading or an HTML block interrupts the table outright.
                closed = row.ends_with('\n') || !is_blank_row(row);
                end = if is_blank_row(row) {
                    row_at + row.len()
                } else {
                    row_at
                };
                break;
            }
            if !row.ends_with('\n') {
                break;
            }
            // Rust's `trim_end` on purpose: this only guesses at glued words,
            // and trailing U+00A0 after the last `|` is no words at all.
            if pipe_cells(row.trim_end()).unwrap_or(0) > header_cells {
                // More cells than the header: usually a model call's next
                // words glued onto the last row. The renderer drops excess
                // cells, so the row ends the table and goes up as prose —
                // nothing in it is lost.
                closed = true;
                end = row_at;
                break;
            }
            rows_end = row_at + row.len();
            end = rows_end;
            j += 1;
        }
        out.push(TableSpan {
            start: at,
            rows_end,
            closed,
            end,
        });
        in_para = false;
        i = j;
    }
    out
}

/// Offsets where a table opens or (once closed) hands over to the next block,
/// and where a complete Setext heading opens or ends (see `setext::cuts`).
fn table_cuts(text: &str) -> impl Iterator<Item = usize> {
    table_spans(text)
        .into_iter()
        .flat_map(|t| {
            let end = t.closed.then_some(t.end);
            std::iter::once(t.start).chain(end)
        })
        .chain(super::setext::cuts(text))
}

/// Byte offset of the next place in `text`, strictly past `from`, where a
/// streaming reply may be committed whole: a block boundary (blank line), the
/// head of a confirmed table, or the end of a closed one. A table head counts
/// because a pipe table interrupts a paragraph in GFM, so the prose above it
/// renders the same alone; a table end counts because a fence or heading may
/// follow it with no blank line between.
///
/// Boundaries inside a table never exist (a table has no blank line), so a
/// cut can only ever land on the table's edges.
pub(super) fn next_cut_after(text: &str, from: usize) -> Option<usize> {
    let table = table_cuts(text).filter(|&c| c > from).min();
    match (next_boundary_after(text, from), table) {
        (Some(b), Some(t)) => Some(b.min(t)),
        (b, t) => b.or(t),
    }
}

/// Whether `at` is a clean commit point (see [`next_cut_after`]).
pub(super) fn is_cut(text: &str, at: usize) -> bool {
    is_block_boundary(text, at)
        || table_cuts(text).any(|c| c == at)
        || super::setext::is_cut(text, at)
}

/// `end` pulled back to the start of its last line when that line could still
/// turn out to be a table header: a pipe row outside a fence whose next line
/// has not arrived yet (or is the delimiter that confirms it). Used by every
/// path that commits a streaming reply's lines raw.
///
/// Whether `| a | b |` is a header or prose is only decided by the NEXT line.
/// Committed raw before that, the header sat in scrollback, which cannot be
/// redrawn — and because the commit landed mid-block, the rest of the block,
/// table included, was latched raw too (review on #2743). Holding the one line
/// back costs at most one line of band height, and only until the next line
/// completes: then it is either a table (rendered whole) or prose (committed).
///
/// `text` is the whole reply, so fence state is walked from its start; `end`
/// must sit on a line start (every raw path cuts after a newline).
pub(super) fn stable_raw_end(text: &str, end: usize) -> usize {
    let mut fence = FenceState::default();
    let mut html = HtmlBlock::default();
    let mut in_para = false;
    let mut last: Option<(usize, &str, bool)> = None;
    let mut at = 0usize;
    for line in text[..end].split_inclusive('\n') {
        // Fenced code or HTML text: never a table header (#2775 review).
        let fenced = html.holds(line, &mut fence)
            || fence.step(line)
            || fence.inside()
            || html.opens(line, in_para);
        in_para = !fenced && !is_blank_row(line) && !is_atx_heading(line);
        last = Some((at, line, fenced));
        at += line.len();
    }
    let Some((start, line, fenced)) = last else {
        return end;
    };
    if fenced || pipe_cells(line).is_none() {
        return end;
    }
    let next = text[end..].split_inclusive('\n').next().unwrap_or("");
    let decided_prose = next.ends_with('\n') && !confirms(line, next);
    if decided_prose { end } else { start }
}

/// Whether `rest` opens with a confirmed table, and that table's span.
pub(super) fn leading_table(rest: &str) -> Option<TableSpan> {
    table_spans(rest).into_iter().find(|t| t.start == 0)
}

/// Body lines of a streaming reply: prose raw, confirmed tables rendered from
/// their complete rows (the row still arriving is not drawn — a half row
/// would reshape the grid on every delta).
///
/// `trim` is how many rows the band is over. When the reply ends in a table
/// that is still open, that many of its oldest body rows (plus one for the
/// marker) are replaced by an `↑ N earlier rows` line under the header, so the
/// header stays readable while the newest rows stream in.
pub(super) fn body_lines(
    text: &str,
    cols: usize,
    theme: &'static crate::cmd::agent::cli::theme::Theme,
    trim: u16,
) -> Vec<Line<'static>> {
    let spans = table_spans(text);
    let mut out = Vec::new();
    let mut pos = 0usize;
    for (n, t) in spans.iter().enumerate() {
        out.extend(raw_body_lines(&text[pos..t.start], cols));
        let src = &text[t.start..t.rows_end];
        let (rendered, marks) = markdown::render_with_rows(src, cols, theme);
        let mut lines = Vec::new();
        let mut at = Vec::with_capacity(marks.len());
        for (i, l) in rendered.lines.into_iter().enumerate() {
            if marks.contains(&i) {
                at.push(lines.len());
            }
            lines.extend(indent_wrapped(l, cols));
        }
        let tail = n + 1 == spans.len() && !t.closed;
        if tail && trim > 0 {
            elide_rows(&mut lines, &at, trim, theme);
        }
        out.extend(lines);
        pos = t.rows_end;
        if tail {
            // The row still arriving is held back until it is complete.
            return out;
        }
    }
    out.extend(raw_body_lines(&text[pos..], cols));
    out
}

/// Replace the oldest whole body rows of a rendered table (row starts in
/// `marks`) with one marker line, removing at least `trim` lines net. The
/// newest row always stays. No-op when the table has fewer than two rows.
fn elide_rows(
    lines: &mut Vec<Line<'static>>,
    marks: &[usize],
    trim: u16,
    theme: &'static crate::cmd::agent::cli::theme::Theme,
) {
    let Some(&first) = marks.first() else {
        return;
    };
    let want = usize::from(trim) + 1;
    let mut cut = 0usize;
    while cut + 1 < marks.len() && marks[cut] - first < want {
        cut += 1;
    }
    if cut == 0 {
        return;
    }
    let end = marks[cut];
    let marker = Line::from(vec![
        Span::raw(super::message::MSG_INDENT),
        Span::styled(format!("  ↑ {cut} earlier rows"), theme.muted),
    ]);
    lines.splice(first..end, [marker]);
}

#[cfg(test)]
#[path = "stream_body_tests.rs"]
mod tests;
