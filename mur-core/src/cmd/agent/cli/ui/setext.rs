//! Setext headings in a still-streaming reply (#2749).
//!
//! A Setext heading is only known to be one when the line AFTER its text
//! arrives: `Title` followed by `=====` (or `-----`) is a heading, followed
//! by anything else it is a paragraph line. Committed raw to scrollback
//! before that, the text sat there as prose and its underline landed raw
//! behind it — `===` as text, `---` as a thematic break.
//!
//! So a raw commit never ends on a paragraph line whose next line is still
//! arriving, and a heading, once its underline completes, is committed whole
//! and rendered — the same rule as the pipe-table holdback in `stream_body`.
//!
//! The scan is deliberately conservative: a line counts as paragraph text
//! only when nothing about it could open another block (list item, quote,
//! table row, HTML, thematic break, indented code). Missing a heading costs
//! only the old raw rendering; inventing one would cut a block in two.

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
    t[run..].trim().is_empty()
}

/// Whether `line` is a thematic break (CommonMark §4.1): three or more of
/// one of `-`, `*`, `_`, spaces allowed between, up to three spaces of indent.
fn is_thematic_break(line: &str) -> bool {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    let t = line.trim();
    let Some(first) = t.bytes().next().filter(|b| matches!(b, b'-' | b'*' | b'_')) else {
        return false;
    };
    indent <= 3
        && t.bytes().all(|b| b == first || b == b' ' || b == b'\t')
        && t.bytes().filter(|&b| b == first).count() >= 3
}

/// Whether `line` can only be paragraph text: it opens no other block.
/// `in_para` decides indented lines — inside a paragraph they continue it,
/// outside one they are indented code.
fn is_text(line: &str, in_para: bool) -> bool {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 && !in_para {
        return false;
    }
    let t = line.trim_start().trim_end();
    let Some(first) = t.bytes().next() else {
        return false;
    };
    if matches!(first, b'>' | b'|' | b'<' | b'\t') {
        return false;
    }
    // Bullet list item: a marker followed by whitespace or nothing.
    if matches!(first, b'-' | b'*' | b'+')
        && t[1..]
            .bytes()
            .next()
            .is_none_or(|b| b == b' ' || b == b'\t')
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
    !ordered_item
}

/// Every line of `text` with its start offset and [`Kind`].
fn classify(text: &str) -> Vec<(usize, &str, Kind)> {
    let mut out = Vec::new();
    let mut fence = FenceState::default();
    // A paragraph of text lines is open (an underline would close it).
    let mut in_para = false;
    // The current block holds something other than text (a list, a quote, a
    // table), so nothing in it may become a heading until a blank line.
    let mut tainted = false;
    let mut at = 0usize;
    for line in text.split_inclusive('\n') {
        let kind = if fence.step(line) || fence.inside() {
            in_para = false;
            tainted = false;
            Kind::Other
        } else if in_para && is_underline(line) {
            in_para = false;
            Kind::Underline
        } else if line.trim().is_empty() || is_atx_heading(line) || is_thematic_break(line) {
            // A thematic break, like a heading, is a whole block on one line.
            in_para = false;
            tainted = false;
            Kind::Other
        } else if !tainted && is_text(line, in_para) {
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

/// Whether `rest` opens with a Setext heading, and that heading.
pub(super) fn leading(rest: &str) -> Option<Setext> {
    headings(rest).into_iter().find(|h| h.start == 0)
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
/// a Setext heading's last text line or underline raw. It stops above the
/// text line when the underline is inside the commit or is the next line,
/// and above a trailing text line whose next line has not completed (that
/// line could still be an underline).
///
/// Holds at most one line, and only until the line after it completes:
/// then it is either a heading (committed rendered) or prose (committed).
pub(super) fn raw_end(text: &str, from: usize, end: usize) -> usize {
    let lines = classify(text);
    let mut end = end;
    for w in lines.windows(2) {
        let ((t_at, _, _), (u_at, _, kind)) = (w[0], w[1]);
        if kind == Kind::Underline && t_at >= from && u_at <= end {
            end = end.min(t_at);
        }
    }
    let Some(i) = lines.iter().position(|&(at, l, _)| at + l.len() == end) else {
        return end;
    };
    let (start, _, kind) = lines[i];
    let undecided = lines.get(i + 1).is_none_or(|&(_, l, _)| !l.ends_with('\n'));
    if kind == Kind::Text && undecided && start >= from {
        start
    } else {
        end
    }
}

#[cfg(test)]
#[path = "setext_tests.rs"]
mod tests;
