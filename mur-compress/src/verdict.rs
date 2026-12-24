//! Which lines of a command's output say how it ended.
//!
//! Every compressor consults this, so a shortened output can never drop the
//! failure (or the passing summary) and read the same either way. It is keyed
//! on the output, not the command: a list of test commands would miss scripts,
//! aliases and pipelines.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

/// Most failure lines (with their context) rescued from one output, or from
/// each part of it in [`find_in_parts`].
const MAX_FAILURE_LINES: usize = 60;
/// Most passing-summary lines rescued; the last ones win.
const MAX_SUMMARY_LINES: usize = 10;
/// Lines kept after a panic or compiler error: the message and location.
const REASON_LINES: usize = 4;
/// Longest line shown whole.
const MAX_LINE_CHARS: usize = 500;

/// Terminal codes, which sit right against the words matched: colours and
/// styles (any parameters ECMA-48 allows, so `38:5:1` too), hyperlinks and
/// titles, and character sets (`tput sgr0` sends one).
static ANSI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\x1b\[[0-?]*[ -/]*[@-~]",
        r"|\x1b\][^\x07\x1b]*(\x07|\x1b\\)",
        r"|\x1b[()][0-9A-Za-z]",
    ))
    .unwrap()
});

/// Matched case-sensitively; see [`is_path_segment`] for what is excluded.
static FAILURE_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(FAILED|FAIL|FAILURE|ERROR|FATAL|PANIC)\b").unwrap());

/// Counts must be non-zero, so `0 failed` in a passing summary is not a
/// failure.
static FAILURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\bpanicked at\b",
        r"|:\d+:\d+: (fatal )?error\b",
        r"|\berror (TS|CS|C|LNK|MSB)\d+",
        r"|\bfatal error( [A-Z]+\d+)?:",
        r"|^[\w./+-]+: error: ",
        r"|\bundefined reference to\b|^Undefined symbols for\b",
        r"|^\s*Traceback \(",
        r"|\bnpm ERR!",
        r"|\*\*\* .*\bError \d+",
        r"|\b[1-9]\d* (tests? )?(failed|failures?|errors?)\b",
        r"|^\[(exit code: |killed |cancelled: )",
    ))
    .unwrap()
});

/// `error: message`. The colon needs a space after it, so `Error::X` is not
/// one; a struct field (`error: String,`) is excluded by how the line ends.
static FAILURE_LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*((error|fatal)(\[\w+\])?|panic|[\w.]*(Error|Exception)):(\s|$)").unwrap()
});

/// Failures whose reason is on the following lines.
static REASON_FOLLOWS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bpanicked at\b|^\s*(error(\[\w+\])?|panic):").unwrap());

static SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*test result: |^\s*Summary \[|\b\d+ (tests? )?passed\b").unwrap()
});

/// A compiler diagnostic, which has the same `path:line:` shape as a grep hit.
static COMPILER_ERROR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^\s:]+:\d+:\d+: (fatal )?error\b").unwrap());

pub(crate) fn is_compiler_error(line: &str) -> bool {
    COMPILER_ERROR.is_match(line)
}

pub(crate) fn strip_ansi(line: &str) -> Cow<'_, str> {
    ANSI.replace_all(line, "")
}

/// True when the word at `start..end` is part of a code path, such as
/// `Level::ERROR`, `logging.ERROR` or `FAILED::from`.
fn is_path_segment(line: &str, start: usize, end: usize) -> bool {
    let before = &line[..start];
    let member = before
        .strip_suffix('.')
        .is_some_and(|b| b.ends_with(|c: char| c.is_alphanumeric() || c == '_'));
    member || before.ends_with("::") || line[end..].starts_with("::")
}

/// Expects a line without colour codes.
fn is_failure(line: &str) -> bool {
    FAILURE.is_match(line)
        || FAILURE_WORD
            .find_iter(line)
            .any(|m| !is_path_segment(line, m.start(), m.end()))
        || (FAILURE_LABEL.is_match(line) && !line.trim_end().ends_with([',', ';', '{', '(']))
}

/// Lines to rescue from an output.
pub(crate) struct Verdict {
    /// Indices to keep, ascending.
    pub keep: BTreeSet<usize>,
    /// Every failure line, rescued or not.
    failures: BTreeSet<usize>,
}

impl Verdict {
    /// Marker telling the reader the shown failures are not all of them.
    /// `shown` says which lines the caller put in its output, for any reason.
    pub fn omitted_note(&self, shown: impl Fn(usize) -> bool) -> Option<String> {
        let omitted = self.failures.iter().filter(|&&i| !shown(i)).count();
        (omitted > 0).then(|| format!("[{omitted} more failure lines not shown]"))
    }
}

/// Pick the lines that carry the outcome. Bounded whatever the input: with too
/// many failures, the first and last ones are kept.
pub(crate) fn find<S: AsRef<str>>(lines: &[S]) -> Verdict {
    find_in_parts(lines, |_| false)
}

/// Like [`find`], but failures on lines that are `unsure` to be output of the
/// command have a limit of their own, so they cannot crowd out the others.
pub(crate) fn find_in_parts<S: AsRef<str>>(lines: &[S], unsure: impl Fn(usize) -> bool) -> Verdict {
    let mut failures = BTreeSet::new();
    let mut parts = [BTreeSet::new(), BTreeSet::new()];
    let mut summaries = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let line = &*strip_ansi(line.as_ref());
        if is_failure(line) {
            failures.insert(i);
            let wanted = &mut parts[usize::from(unsure(i))];
            wanted.insert(i);
            if REASON_FOLLOWS.is_match(line) {
                wanted.extend(i + 1..(i + 1 + REASON_LINES).min(lines.len()));
            }
        } else if SUMMARY.is_match(line) {
            summaries.push(i);
        }
    }

    let mut keep = BTreeSet::new();
    for wanted in &parts {
        let half = MAX_FAILURE_LINES / 2;
        keep.extend(wanted.iter().take(half));
        keep.extend(wanted.iter().rev().take(MAX_FAILURE_LINES - half));
    }
    keep.extend(summaries.iter().rev().take(MAX_SUMMARY_LINES));
    Verdict { keep, failures }
}

/// Shorten an over-long line from the middle, so both ends stay readable.
pub(crate) fn clip(line: &str) -> String {
    let total = line.chars().count();
    if total <= MAX_LINE_CHARS {
        return line.to_string();
    }
    let half = MAX_LINE_CHARS / 2;
    let head: String = line.chars().take(half).collect();
    let tail: String = line.chars().skip(total - half).collect();
    format!("{head}...[{} chars]...{tail}", total - 2 * half)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passing_output_and_prose_are_not_failures() {
        for line in [
            "test result: ok. 4 passed; 0 failed; 0 ignored",
            "test errors::fail_closed ... ok",
            "0 errors, 0 warnings",
            "    let error = parse(input)?;",
            "this can fail when the disk is full",
        ] {
            assert!(!is_failure(line), "{line}");
        }
    }

    #[test]
    fn clip_keeps_both_ends_and_char_boundaries() {
        let long = format!("開頭{}結尾", "字".repeat(2000));
        let out = clip(&long);
        assert!(out.starts_with("開頭") && out.ends_with("結尾"));
        assert!(out.chars().count() < MAX_LINE_CHARS + 40);
        assert_eq!(clip("short"), "short");
    }
}
