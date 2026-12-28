//! The full name of a `mur pty` session: `<stem>-[l][x]<8 hex digits>`.
//!
//! The caller picks the stem. The digits are random, so an approval given for
//! one terminal never matches a later one with the same stem. The marks tell
//! the classifier, which sees only the command line, about the terminal.

use std::fmt;

/// Longest full name; socket paths have a small OS limit.
pub const MAX_NAME: usize = 32;
/// Hex digits in a name.
pub const DIGITS: usize = 8;
/// Longest stem that still fits with `-`, both marks and the digits.
pub const MAX_STEM: usize = MAX_NAME - "-lx".len() - DIGITS;

const LOCAL: char = 'l';
const MOVED: char = 'x';

/// What a name says about its terminal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Marks {
    /// Not started with `ssh`, so network commands in it ask every time.
    pub local: bool,
    /// May have changed user or host, so `exit` may lead back to another one.
    pub moved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionName {
    stem: String,
    marks: Marks,
    digits: String,
}

impl SessionName {
    /// `None` when `stem` is not a valid one or `digits` are not
    /// [`DIGITS`] lowercase hex digits.
    pub fn new(stem: &str, marks: Marks, digits: &str) -> Option<Self> {
        (valid_stem(stem) && valid_digits(digits)).then(|| Self {
            stem: stem.to_owned(),
            marks,
            digits: digits.to_owned(),
        })
    }

    /// Read a full name back. `None` for a bare stem.
    pub fn parse(full: &str) -> Option<Self> {
        let (stem, suffix) = full.rsplit_once('-')?;
        let after_local = suffix.strip_prefix(LOCAL);
        let rest = after_local.unwrap_or(suffix);
        let after_moved = rest.strip_prefix(MOVED);
        let marks = Marks {
            local: after_local.is_some(),
            moved: after_moved.is_some(),
        };
        Self::new(stem, marks, after_moved.unwrap_or(rest))
    }

    pub fn stem(&self) -> &str {
        &self.stem
    }

    pub fn marks(&self) -> Marks {
        self.marks
    }
}

impl fmt::Display for SessionName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mark = |on: bool, c: char| if on { c.to_string() } else { String::new() };
        let (l, x) = (mark(self.marks.local, LOCAL), mark(self.marks.moved, MOVED));
        write!(f, "{}-{l}{x}{}", self.stem, self.digits)
    }
}

/// Is `stem` something a caller may name a session?
pub fn valid_stem(stem: &str) -> bool {
    (1..=MAX_STEM).contains(&stem.len())
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_digits(digits: &str) -> bool {
    digits.len() == DIGITS
        && digits
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: &str = "9f31c2ab";

    fn marks(local: bool, moved: bool) -> Marks {
        Marks { local, moved }
    }

    #[test]
    fn marks_are_written_before_the_digits_and_read_back() {
        for (m, full) in [
            (marks(false, false), "prod-9f31c2ab"),
            (marks(true, false), "prod-l9f31c2ab"),
            (marks(false, true), "prod-x9f31c2ab"),
            (marks(true, true), "prod-lx9f31c2ab"),
        ] {
            let name = SessionName::new("prod", m, D).unwrap();
            assert_eq!(name.to_string(), full);
            assert_eq!(SessionName::parse(full), Some(name));
        }
    }

    #[test]
    fn a_stem_may_look_like_a_suffix() {
        let name = SessionName::parse("a-x9f31c2ab-l00000000").unwrap();
        assert_eq!(name.stem(), "a-x9f31c2ab");
        assert_eq!(name.marks(), marks(true, false));
    }

    #[test]
    fn what_is_not_a_full_name_is_refused() {
        for bad in [
            "prod",
            "prod-9f31c2a",
            "prod-9f31c2abc",
            "prod-9F31C2AB",
            "prod-xl9f31c2ab",
            "prod-ll9f31c2ab",
            "prod-z9f31c2ab",
            "-9f31c2ab",
            "pr/od-9f31c2ab",
            "",
        ] {
            assert_eq!(SessionName::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_longest_stem_fits_with_both_marks() {
        let longest = "n".repeat(21);
        let name = SessionName::new(&longest, marks(true, true), D).unwrap();
        assert_eq!(name.to_string().len(), 32);
        assert!(valid_stem(&longest));
        assert!(!valid_stem(&"n".repeat(22)));
        // Refused without the marks too: a later `x` would not fit.
        let long = format!("{}-{D}", "n".repeat(22));
        assert_eq!(SessionName::parse(&long), None);
    }

    #[test]
    fn a_stem_is_letters_digits_dash_and_underscore() {
        assert!(valid_stem("a-B_9"));
        for bad in ["", "a.b", "../x", "a b", "é"] {
            assert!(!valid_stem(bad), "{bad:?}");
        }
    }
}
