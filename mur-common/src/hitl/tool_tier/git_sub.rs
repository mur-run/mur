//! Finds a `git` subcommand behind git's own options.
//!
//! `git -C dir push` publishes just as `git push` does. This reads the words
//! after each `git` the way bash splits them, because an option's value may
//! hold spaces (`-C "$HOME/a b"`). It is used next to the plain "word after
//! `git`" check, so it can only raise a tier.

use crate::hitl::{dest::is_blank, quoting};

/// Global options whose value is the next word. Lowercase, like the text the
/// deny-lists read, so `-c` stands for `-C` too.
const VALUE_OPTIONS: &[&str] = &[
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--config-env",
    "--attr-source",
    "--super-prefix",
];

/// Limits that keep the scan linear however many `git` words the text holds.
/// Options past either limit count as unreadable, which asks.
const MAX_WORD_BYTES: usize = 4096;
const MAX_OPTIONS: usize = 64;

/// What the trigger names when the options could not be read.
const UNREADABLE: &str = "<unreadable options>";
/// `-c alias.x=push x` runs a subcommand under another name.
const ALIAS: &str = "-c alias";
const ALIAS_KEY: &str = "alias.";
const CONFIG_ENV: &str = "--config-env=";

/// How many layers of escaping are read: one for each `bash -c "…"` around
/// the `git`, and one for a `'\''` in it.
const MAX_LAYERS: usize = 5;

/// The first of `subs` that a `git` in `text` runs. `text` is the command as
/// written: with its quotes removed, `-C "x push"` would read as a push.
pub(super) fn behind_options(text: &str, subs: &[&str]) -> Option<String> {
    let mut text = text.to_ascii_lowercase();
    for _ in 0..MAX_LAYERS {
        if let Some(found) = find(&text, subs) {
            return Some(found);
        }
        text = unescaped(&text)?;
    }
    None
}

/// `text` as the script inside a `"…"` is received, or `None` when nothing in
/// it is escaped: `bash -c "git -C \"a b\" push"` runs `git -C "a b" push`.
fn unescaped(text: &str) -> Option<String> {
    // The same for `'…'`, where a quote is written `'\''`.
    if text.contains(r"'\''") {
        return Some(text.replace(r"'\''", "'"));
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match chars.peek() {
            Some('\n') if c == '\\' => {
                chars.next();
            }
            Some(&next @ ('"' | '\\' | '$' | '`')) if c == '\\' => {
                out.push(next);
                chars.next();
            }
            _ => out.push(c),
        }
    }
    (out.len() < text.len()).then_some(out)
}

fn find(text: &str, subs: &[&str]) -> Option<String> {
    let mut before = None;
    text.char_indices().find_map(|(at, c)| {
        let starts_word = before.replace(c).is_none_or(|b| {
            matches!(b, '/' | '`' | '\\' | '\n') || is_quote(b) || is_blank(b) || ends_command(b)
        });
        if !starts_word {
            return None;
        }
        subcommand(after_git(&text[at..])?, subs)
    })
}

/// What follows the word `git`, however it is quoted (`g"i"t`, `\git`).
fn after_git(text: &str) -> Option<&str> {
    let mut rest = text;
    for letter in "git".chars() {
        rest = skip_quoting(rest.strip_prefix(letter)?);
    }
    rest.starts_with(is_blank).then_some(rest)
}

fn skip_quoting(mut text: &str) -> &str {
    while let Some(next) = text
        .strip_prefix("\\\n")
        .or_else(|| text.strip_prefix(['"', '\'', '\\']))
    {
        text = next;
    }
    text
}

fn subcommand(mut rest: &str, subs: &[&str]) -> Option<String> {
    for _ in 0..MAX_OPTIONS {
        let word = next_word(rest)?;
        let value = word.value();
        if value.starts_with('-') {
            rest = word.rest;
            if value
                .strip_prefix(CONFIG_ENV)
                .is_some_and(|v| v.starts_with(ALIAS_KEY))
            {
                return Some(ALIAS.to_string());
            }
            if VALUE_OPTIONS.contains(&value.as_str()) {
                let operand = next_word(rest)?;
                if operand.cut {
                    return Some(UNREADABLE.to_string());
                }
                if operand.value().starts_with(ALIAS_KEY) {
                    return Some(ALIAS.to_string());
                }
                rest = operand.rest;
            }
        } else if value.starts_with(['$', '`']) {
            // `git $OPTS push`: may expand to options, or to nothing.
            rest = word.rest;
        } else {
            // Up to the first quote as well: in `bash -c "git -C d push" "x"`
            // the quote after `push` closes the script, not a part of the word.
            let lead = word.raw.split(is_quote).find(|s| !s.is_empty());
            return subs
                .iter()
                .find(|s| value == **s || lead == Some(**s))
                .map(|s| (*s).to_string());
        }
        if word.cut {
            break;
        }
    }
    Some(UNREADABLE.to_string())
}

struct Word<'a> {
    raw: &'a str,
    rest: &'a str,
    /// Longer than [`MAX_WORD_BYTES`]: where it ends is not known.
    cut: bool,
}

impl Word<'_> {
    fn value(&self) -> String {
        quoting::stripped(self.raw).unwrap_or_else(|| self.raw.to_string())
    }
}

/// The next word of the same command, or `None` when the command ends.
fn next_word(text: &str) -> Option<Word<'_>> {
    let mut text = text.trim_start_matches(is_blank);
    while let Some(next) = text.strip_prefix("\\\n") {
        text = next.trim_start_matches(is_blank);
    }
    if text.is_empty() || text.starts_with(ends_command) {
        return None;
    }
    // What closes each open quote or substitution, innermost last.
    let mut open: Vec<char> = Vec::new();
    let mut opened_at = 0;
    let mut before = ' ';
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        if at >= MAX_WORD_BYTES {
            let end = if open.is_empty() { at } else { opened_at };
            return Some(Word {
                raw: &text[..end],
                rest: &text[at..],
                cut: true,
            });
        }
        let inner = open.last().copied();
        let depth = open.len();
        match c {
            c if inner == Some(c) => {
                open.pop();
            }
            _ if inner == Some('\'') => {}
            '\\' => {
                chars.next();
            }
            '\'' if inner != Some('"') => open.push(c),
            '"' | '`' => open.push(c),
            '(' if before == '$' || inner == Some(')') => open.push(')'),
            c if inner.is_none() && (is_blank(c) || ends_command(c)) => {
                return Some(Word {
                    raw: &text[..at],
                    rest: &text[at..],
                    cut: false,
                });
            }
            _ => {}
        }
        if depth == 0 && !open.is_empty() {
            opened_at = at;
        }
        before = c;
    }
    // A quote that never closes here belongs to the script around this `git`
    // (`bash -c 'git push'`), so the word ends at it.
    let end = if open.is_empty() {
        text.len()
    } else {
        opened_at
    };
    let rest = text[end..].chars().next().map_or(0, char::len_utf8);
    Some(Word {
        raw: &text[..end],
        rest: &text[end + rest..],
        cut: false,
    })
}

fn is_quote(c: char) -> bool {
    matches!(c, '"' | '\'')
}

fn ends_command(c: char) -> bool {
    matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>' | '\n')
}
