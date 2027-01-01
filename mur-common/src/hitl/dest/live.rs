//! What bash still changes in a [`Word`] before the command gets it.
//!
//! A rule that reads arguments may only trust the ones bash passes. In
//! `gh api "$X" repos/o/r` the text is `$X` and the argument may be
//! `-XDELETE`. Judged on [`Word::raw`], because the quotes decide.

use super::Word;
use super::shell_flow::plain_ref;

/// What may follow a `$` that expands, besides a letter or a digit. Any other
/// `$` is an ordinary character: `"^foo$"`.
const EXPANDS_AFTER_DOLLAR: &[char] = &['_', '{', '(', '[', '*', '@', '#', '?', '-', '$', '!'];

/// Unquoted characters that turn one word into file names or alternatives.
const PATTERN_CHARS: &[char] = &['*', '?', '[', '{'];

/// Pattern characters that stand for themselves when they are the whole word:
/// the `test` builtin and the group keyword.
const LITERAL_ALONE: &[&str] = &["[", "{"];

/// Variables the shell or the runtime sets to an absolute path.
const PATH_VARS: &[&str] = &["HOME", "PWD", "OLDPWD", "TMPDIR"];

/// Stands for the rest of a word nobody has seen. No argument can hold it.
pub(in crate::hitl) const UNKNOWN: char = '\0';

impl Word {
    /// The argument a rule may judge: the exact text, or the part before the
    /// first expansion and [`UNKNOWN`]. `None` if it may turn out to be a flag
    /// or several words: `"$X"`, `*.rs`, `"-$X"`, any unquoted `$X`.
    pub(super) fn judged(&self) -> Option<String> {
        let mut known = String::new();
        let mut live = false;
        let mut quote = None;
        for (at, c) in self.raw.char_indices() {
            if quote == Some(c) {
                quote = None;
                continue;
            }
            if quote.is_none() && matches!(c, '\'' | '"') {
                quote = Some(c);
                continue;
            }
            let rest = &self.raw[at..];
            let dollar = c == '$' && quote != Some('\'') && dollar_expands(rest);
            if dollar && quote.is_none() {
                return None;
            }
            let pattern = quote.is_none()
                && PATTERN_CHARS.contains(&c)
                && !LITERAL_ALONE.contains(&self.raw.as_str());
            if (dollar || pattern) && !live {
                live = true;
                if known.is_empty() && plain_ref(rest).is_some_and(|(n, _)| PATH_VARS.contains(&n))
                {
                    known.push('/');
                }
            }
            if !live {
                known.push(c);
            }
        }
        if live {
            if known.is_empty() || known.starts_with('-') {
                return None;
            }
            known.push(UNKNOWN);
        }
        Some(known)
    }

    /// Does the command get exactly `text`? (`~` aside: it becomes a path.)
    pub(super) fn is_exact(&self) -> bool {
        self.judged().is_some_and(|t| !t.ends_with(UNKNOWN))
    }
}

/// Does the `$` that starts `rest` start an expansion?
fn dollar_expands(rest: &str) -> bool {
    rest.chars()
        .nth(1)
        .is_some_and(|c| c.is_ascii_alphanumeric() || EXPANDS_AFTER_DOLLAR.contains(&c))
}

#[cfg(test)]
mod tests;
