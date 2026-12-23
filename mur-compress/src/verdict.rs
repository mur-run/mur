//! Which lines of a command's output say how it ended.
//!
//! Every compressor consults this, so a shortened output can never drop the
//! failure (or the passing summary) and read the same either way. It is keyed
//! on the output, not the command: a list of test commands would miss scripts,
//! aliases and pipelines.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

/// Most failure lines (with their context) rescued from one output.
const MAX_FAILURE_LINES: usize = 60;
/// Most passing-summary lines rescued; the last ones win.
const MAX_SUMMARY_LINES: usize = 10;
/// Lines kept after a panic or compiler error: the message and location.
const REASON_LINES: usize = 4;
/// Longest line shown whole.
const MAX_LINE_CHARS: usize = 500;

/// Upper-case words are matched case-sensitively and counts must be non-zero,
/// so `0 failed` in a passing summary is not a failure.
static FAILURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(FAILED|FAIL|FAILURE|ERROR|FATAL|PANIC)\b",
        r"|\bpanicked at\b",
        r"|^\s*(error|fatal)(\[\w+\])?:",
        r"|:\d+:\d+: (fatal )?error\b",
        r"|\berror TS\d+",
        r"|^\s*[\w.]*(Error|Exception):",
        r"|^\s*Traceback \(",
        r"|\bnpm ERR!",
        r"|\*\*\* .*\bError \d+",
        r"|\b[1-9]\d* (tests? )?(failed|failures?|errors?)\b",
        r"|^\[(exit code: |killed |cancelled: )",
    ))
    .unwrap()
});

/// Failures whose reason is on the following lines.
static REASON_FOLLOWS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bpanicked at\b|^\s*error(\[\w+\])?:").unwrap());

static SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*test result: |^\s*Summary \[|\b\d+ (tests? )?passed\b").unwrap()
});

/// A compiler diagnostic, which has the same `path:line:` shape as a grep hit.
static COMPILER_ERROR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^\s:]+:\d+:\d+: (fatal )?error\b").unwrap());

pub(crate) fn is_compiler_error(line: &str) -> bool {
    COMPILER_ERROR.is_match(line)
}

/// Lines to rescue from an output.
pub(crate) struct Verdict {
    /// Indices to keep, ascending.
    pub keep: BTreeSet<usize>,
    /// Failure lines left out because there were too many.
    pub failures_omitted: usize,
}

impl Verdict {
    /// Marker telling the reader the shown failures are not all of them.
    pub fn omitted_note(&self) -> Option<String> {
        (self.failures_omitted > 0)
            .then(|| format!("[{} more failure lines not shown]", self.failures_omitted))
    }
}

/// Pick the lines that carry the outcome. Bounded whatever the input: with too
/// many failures, the first and last ones are kept.
pub(crate) fn find<S: AsRef<str>>(lines: &[S]) -> Verdict {
    let mut failures = BTreeSet::new();
    let mut wanted = BTreeSet::new();
    let mut summaries = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let line = line.as_ref();
        if FAILURE.is_match(line) {
            failures.insert(i);
            wanted.insert(i);
            if REASON_FOLLOWS.is_match(line) {
                wanted.extend(i + 1..(i + 1 + REASON_LINES).min(lines.len()));
            }
        } else if SUMMARY.is_match(line) {
            summaries.push(i);
        }
    }

    let mut keep: BTreeSet<usize> = if wanted.len() > MAX_FAILURE_LINES {
        let half = MAX_FAILURE_LINES / 2;
        let first = wanted.iter().take(half);
        let last = wanted.iter().rev().take(MAX_FAILURE_LINES - half);
        first.chain(last).copied().collect()
    } else {
        wanted
    };
    let failures_omitted = failures.difference(&keep).count();
    keep.extend(summaries.iter().rev().take(MAX_SUMMARY_LINES));
    Verdict {
        keep,
        failures_omitted,
    }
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
            assert!(!FAILURE.is_match(line), "{line}");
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
