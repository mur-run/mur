//! Which lines of an output belong to a diff hunk.
//!
//! A changed line must never be hidden, and only real context may be called
//! unchanged. So markers are enough to call a line changed near a hunk, but
//! context counts only in a hunk whose lines add up to what its header says.
//! Everything else is text, however much it looks like a diff: source code that
//! mentions one, a commit message, or whatever a command printed afterwards.

use std::borrow::Cow;

use crate::verdict::strip_ansi;

/// Most lines of other output between a hunk header and the hunk's first line.
/// With more, the header is a stray line, not the start of a hunk.
const MAX_LINES_BEFORE_HUNK: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Hunk header, or the `\ No newline at end of file` note.
    Header,
    /// Added or removed on at least one side.
    Change,
    /// Inside a hunk and the same on every side.
    Context,
    /// Looks like context, but the hunk's count does not add up, so it may be
    /// other output.
    Unsure,
    /// Not part of a hunk.
    Text,
}

/// Lines a hunk still has to deliver, per side.
struct Remaining {
    /// One entry per parent: a merge has several, and as many marker columns.
    old: Vec<usize>,
    new: usize,
}

impl Remaining {
    /// Parse `@@ -1,2 +1,2 @@`, or `@@@ -1,2 -1,2 +1,3 @@@` for a merge.
    fn from_header(line: &str) -> Option<Self> {
        let ats = line.bytes().take_while(|b| *b == b'@').count();
        let parents = ats.checked_sub(1).filter(|p| *p > 0)?;
        let mut words = line[ats..].strip_prefix(' ')?.split(' ');
        let old = (0..parents)
            .map(|_| range_len(words.next()?.strip_prefix('-')?))
            .collect::<Option<Vec<_>>>()?;
        let new = range_len(words.next()?.strip_prefix('+')?)?;
        (words.next()? == &line[..ats]).then_some(Self { old, new })
    }

    fn is_done(&self) -> bool {
        self.new == 0 && self.old.iter().all(|n| *n == 0)
    }

    /// Account for `line`, or return false if the hunk has no room for it.
    /// Expects a line that has a [`shape`].
    fn take(&mut self, line: &str) -> bool {
        // With `diff.suppressBlankEmpty`, a blank context line has no markers.
        let marker = |side: usize| line.as_bytes().get(side).copied().unwrap_or(b' ');
        // A removed line is on the sides marked `-`. Any other line is in the
        // result, and on the sides not marked `+`.
        let removed = (0..self.old.len()).any(|side| marker(side) == b'-');
        let on_side = if removed { b'-' } else { b' ' };
        let fits = (removed || self.new > 0)
            && (0..self.old.len()).all(|side| marker(side) != on_side || self.old[side] > 0);
        if fits {
            self.new -= usize::from(!removed);
            for (side, left) in self.old.iter_mut().enumerate() {
                *left -= usize::from(marker(side) == on_side);
            }
        }
        fits
    }
}

/// What the markers of `line` say it would be in a hunk with this many parents,
/// or `None` if it cannot be part of one. Trailing spaces may have been trimmed,
/// so a line can be shorter than its markers.
fn shape(line: &str, parents: usize) -> Option<Kind> {
    let markers = &line.as_bytes()[..parents.min(line.len())];
    if !markers.iter().all(|m| matches!(m, b' ' | b'+' | b'-')) {
        return None;
    }
    Some(if markers.iter().all(|m| *m == b' ') {
        Kind::Context
    } else {
        Kind::Change
    })
}

/// Starts a file's section in git's output. Expects a line without colour codes.
pub(crate) fn is_file_header(line: &str) -> bool {
    ["diff --git ", "diff --cc ", "diff --combined "]
        .iter()
        .any(|p| line.starts_with(p))
}

/// True where the next file of a plain `diff -u` starts.
fn is_next_file(lines: &[Cow<str>]) -> bool {
    matches!(lines, [old, new, hunk, ..] if old.starts_with("--- ")
        && new.starts_with("+++ ")
        && Remaining::from_header(hunk).is_some())
}

/// Length in a `start,length` range; a bare `start` means one line.
fn range_len(range: &str) -> Option<usize> {
    let (start, len) = range.split_once(',').unwrap_or((range, "1"));
    start.parse::<usize>().ok()?;
    len.parse().ok()
}

/// Classify every line. The input holds a diff iff some line is a `Change`.
pub(crate) fn classify(lines: &[&str]) -> Vec<Kind> {
    let lines: Vec<Cow<str>> = lines.iter().map(|l| strip_ansi(l)).collect();
    let mut kinds = vec![Kind::Text; lines.len()];
    let mut i = 0;
    while i < lines.len() {
        let Some(mut left) = Remaining::from_header(&lines[i]) else {
            i += 1;
            continue;
        };
        let parents = left.old.len();
        let start = i;
        i += 1;
        // False once anything shows the lines are not just this hunk's.
        let mut exact = true;
        // True once a line with markers shows that the header starts a hunk.
        // A header that promises nothing is stale, and judged by what follows.
        let mut begun = left.is_done();
        while i < lines.len() && !left.is_done() {
            let line = &*lines[i];
            if line.starts_with("\\ ") {
                kinds[i] = Kind::Header;
            } else if let Some(kind) = shape(line, parents) {
                begun |= !line.is_empty();
                if left.take(line) {
                    kinds[i] = kind;
                } else if line.is_empty() && (begun || i - start <= MAX_LINES_BEFORE_HUNK) {
                    // Not this hunk's, and no sign that the hunk is over.
                    exact = false;
                } else {
                    break;
                }
            } else if Remaining::from_header(line).is_some()
                || is_file_header(line)
                || (!begun && i - start > MAX_LINES_BEFORE_HUNK)
            {
                break;
            } else {
                // Other output, such as stderr, landed inside the hunk.
                exact = false;
            }
            i += 1;
        }
        exact &= left.is_done();

        // More lines of the same shape mean that the header counts too few, or
        // that indented output used up the count. Either way the hunk's own
        // lines may still follow, even after lines that cannot be part of it.
        // Blank lines alone can use up a short count before the hunk begins.
        while i < lines.len()
            && (begun || i - start <= MAX_LINES_BEFORE_HUNK)
            && !is_next_file(&lines[i..])
        {
            if lines[i].starts_with("\\ ") {
                kinds[i] = Kind::Header;
            } else if let Some(kind) = shape(&lines[i], parents) {
                if !lines[i].is_empty() {
                    begun = true;
                    exact = false;
                    kinds[i] = kind;
                }
            } else if (begun && exact)
                || Remaining::from_header(&lines[i]).is_some()
                || is_file_header(&lines[i])
            {
                break;
            } else {
                exact = false;
            }
            i += 1;
        }

        let body = &mut kinds[start + 1..i];
        if !body.contains(&Kind::Change) {
            body.fill(Kind::Text);
            continue;
        }
        if !exact {
            for kind in body.iter_mut().filter(|k| **k == Kind::Context) {
                *kind = Kind::Unsure;
            }
        }
        kinds[start] = Kind::Header;
    }
    kinds
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_shapes() {
        let len = |l| Remaining::from_header(l).map(|r| (r.old, r.new));
        assert_eq!(len("@@ -1,2 +3,4 @@"), Some((vec![2], 4)));
        assert_eq!(len("@@ -1 +1 @@ fn main() {"), Some((vec![1], 1)));
        assert_eq!(len("@@@ -1,2 -3 +0,0 @@@"), Some((vec![2, 1], 0)));
        for bad in [
            "",
            "@",
            "@@",
            "@ -1 +1 @",
            "@@ -1,2 @@",
            "@@ -1,2 +1,x @@",
            "@@ -1,2 +1,2",
            "@@@ -1,2 +1,2 @@@",
            "@@ -1,2 +1,2 @@@",
            " @@ -1,2 +1,2 @@",
        ] {
            assert_eq!(len(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_change_on_either_side_of_a_merge_is_a_change() {
        let lines = ["@@@ -1,3 -1,3 +1,3 @@@", "  a", " +b", "+ c", "- d", " -e"];
        let mut want = vec![Kind::Change; lines.len()];
        want[0] = Kind::Header;
        want[1] = Kind::Context;
        assert_eq!(classify(&lines), want);
    }

    /// The marker columns may end inside a multi-byte character.
    #[test]
    fn non_ascii_text_after_a_hunk_header() {
        let lines = ["@@@ -1,2 -1,2 +1,2 @@@", "字", "é"];
        assert_eq!(classify(&lines), vec![Kind::Text; 3]);
    }
}
