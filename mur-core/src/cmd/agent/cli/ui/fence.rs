//! Fenced code block tracking for the streaming scanners.
//!
//! Every scanner that walks a streaming reply line by line — block boundaries
//! in `band`, table detection in `stream_body` — must agree with the renderer
//! about which lines are code. They used to toggle on any line opening with
//! ```` ``` ```` or `~~~`, so a `~~~` line inside a backtick fence "closed" it
//! and the code after it was read as a table (or a commit point).
//!
//! The rule here is CommonMark §4.5: a fence opens with a run of at least three
//! backticks or tildes; a backtick opener's info string may not contain a
//! backtick; it closes only on a run of the SAME character at least as long as
//! the opener, followed by nothing but whitespace. An unclosed fence runs to
//! the end of the text.
//!
//! One deliberate departure: indentation is ignored. CommonMark says four or
//! more spaces of indent is not a fence, but these scanners do not track list
//! nesting, and models routinely put fences inside nested list items indented
//! past three spaces. Honouring the indent limit would misread those, which is
//! worse than accepting a rare indented code block that looks like a fence.

/// An open fence: its marker character and run length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Fence {
    marker: u8,
    len: usize,
}

/// Indentation stripped, then the marker run (if any) and what follows.
/// Only space and tab indent (CommonMark §2.1): after VT, FF or a Unicode
/// space a marker run is text to the renderer, not a fence (#2761 review).
fn marker_run(line: &str) -> Option<(u8, usize, &str)> {
    let t = line.trim_start_matches([' ', '\t']);
    let marker = *t.as_bytes().first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let len = t.bytes().take_while(|&b| b == marker).count();
    (len >= 3).then(|| (marker, len, &t[len..]))
}

/// The fence `line` opens, when it is a valid opener.
pub(super) fn opener(line: &str) -> Option<Fence> {
    let (marker, len, info) = marker_run(line)?;
    if marker == b'`' && info.contains('`') {
        return None;
    }
    Some(Fence { marker, len })
}

impl Fence {
    /// Whether `line` closes this fence.
    pub(super) fn closed_by(self, line: &str) -> bool {
        marker_run(line).is_some_and(|(marker, len, rest)| {
            // Only spaces may trail a closer (pulldown-cmark's
            // `scan_closing_code_fence`); after a tab, VT or FF it is code.
            marker == self.marker
                && len >= self.len
                && rest
                    .trim_end_matches(['\n', '\r'])
                    .bytes()
                    .all(|b| b == b' ')
        })
    }
}

/// Fence state across a line-by-line walk.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct FenceState(Option<Fence>);

impl FenceState {
    /// Feed the next line. Returns whether it is a fence line (an opener or
    /// the closer of the open fence) — such a line is neither prose nor code.
    pub(super) fn step(&mut self, line: &str) -> bool {
        match self.0 {
            Some(f) if f.closed_by(line) => {
                self.0 = None;
                true
            }
            Some(_) => false,
            None => {
                self.0 = opener(line);
                self.0.is_some()
            }
        }
    }

    /// Whether the walk is currently inside a fenced code block.
    pub(super) fn inside(self) -> bool {
        self.0.is_some()
    }
}

#[cfg(test)]
#[path = "fence_tests.rs"]
mod tests;
