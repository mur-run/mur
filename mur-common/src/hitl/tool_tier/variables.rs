//! A command with its variables written out, for the deny-lists.
//!
//! The lists compare words, and bash makes words out of variables: `A=push;
//! git $A origin y` pushes, and `r$@m -rf y` runs `rm`. [`Variables::write_out`]
//! repeats each command that uses a variable, once for every value the text
//! gives it, and with nothing where the text gives none. That is always read
//! together with the text as written, so it can only raise a tier: a wrong
//! guess costs a prompt, never hides a word.
//!
//! Values come from `NAME=value`, `NAME=(…)`, `for NAME in …`,
//! `${NAME:-value}`, `${NAME:=value}` and, for `$@` and `$1`, the words after
//! a function's name.
//! They are looked for in the plain text, inside quotes and heredocs too, and
//! count wherever they stand: a loop may run a later line first.
//!
//! Not covered: a value the line does not show (`git $(echo push)`,
//! `read x < f`, one from the environment), and the arguments left after a
//! `shift`.

use std::collections::{HashMap, HashSet};

use super::git_sub::{after_redirection, next_word};
use crate::hitl::dest::{Destination, classify_bash, is_blank};

/// Limits that keep the scan short, for all values and for all that is
/// written out. A command past one of them counts as unreadable, which asks.
const MAX_BINDINGS: usize = 4096;
const MAX_BYTES: usize = 1 << 20;

/// What the trigger names then. It is one of the deny-listed words.
pub(super) const UNREADABLE: &str = "unreadable-variables";

/// Every combination of the values in one command is read, up to this much
/// text. Past it each value is still read once.
const MAX_COMBINED: usize = 1 << 13;

/// A value made of other values (`x+=y`) is read with this many combinations
/// of them, the latest first: every `+=` would double their number.
const MAX_DERIVED: usize = 16;

/// A longer `${…}`, `$(…)` or `NAME=(…)` is not read to its end.
const MAX_EXPANSION: usize = 256;

/// How many words after a function's name are read.
const MAX_ARGS: usize = 32;

/// A longer command is not checked for being a read, because the proof can
/// take quadratic time. It is scanned instead.
const MAX_PROVED: usize = 4096;

/// All arguments of a function: `$@`, and `$*` too.
const ALL_ARGS: &str = "@";

/// Gives `$@` its value the way a call does: `set -- push origin`.
const SET: &str = "set";

/// For `${x:+word}` with an `x` the line does not set: it may still be set.
const SET_ELSEWHERE: &[String] = &[String::new()];

/// `text`, then each command in it that uses a variable, written out with the
/// values `cmd` gives them. One that only reads is left out: its words are
/// data, as in `c=npm; grep "$c" f > out.txt`.
pub(super) fn with_values(text: &str, cmd: &str) -> String {
    if !text.contains(['$', '`']) {
        return text.to_string();
    }
    let written = Variables::in_text(&joined_lines(cmd))
        .and_then(|vars| vars.write_out(&joined_lines(text), &mut 0));
    let mut out = text.to_string();
    for command in written.unwrap_or_else(|| vec![UNREADABLE.to_string()]) {
        if !only_reads(&command) {
            out.push_str(" ; ");
            out.push_str(&command);
        }
    }
    out
}

/// `text` without its line continuations, as bash reads it: `$\⏎c` is `$c`.
fn joined_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (c, chars.clone().next()) {
            ('\\', Some('\n')) => drop(chars.next()),
            // An escaped backslash does not escape what follows it.
            ('\\', Some(next)) => {
                out.extend([c, next]);
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

/// Is `command` proved to only read, apart from the files it writes that to?
fn only_reads(command: &str) -> bool {
    if command.len() > MAX_PROVED {
        return false;
    }
    let mut read = String::with_capacity(command.len());
    let mut rest = command.trim();
    while let Some(c) = rest.chars().next() {
        if let Some(word) = next_word(rest) {
            rest = word.rest;
            // The `2` of `2>file`.
            let is_stream =
                rest.starts_with(['<', '>']) && word.raw.bytes().all(|b| b.is_ascii_digit());
            if !is_stream {
                read.extend([word.raw, " "]);
            }
        } else if let Some(after) = after_redirection(rest) {
            // A command in the name of the file runs: `> $(cmd)`.
            if rest[..rest.len() - after.len()].contains(['$', '`', '(']) {
                return false;
            }
            rest = after;
        } else if matches!(c, '|' | '&' | ';') || is_blank(c) {
            read.push(c);
            rest = &rest[c.len_utf8()..];
        } else {
            return false;
        }
    }
    classify_bash(&read).is_some_and(|scope| scope.dest == Destination::Local)
}

/// The values a command gives its variables.
#[derive(Default)]
pub(in crate::hitl) struct Variables {
    values: HashMap<String, Vec<String>>,
    bindings: usize,
    bytes: usize,
}

impl Variables {
    /// The values found in `text`, or `None` when there are too many.
    pub(in crate::hitl) fn in_text(text: &str) -> Option<Self> {
        let mut vars = Self::default();
        for found in expansions(text).filter(|e| e.operator == Some('=')) {
            vars.bind(found.name, found.word.unwrap_or_default(), false)?;
        }
        let functions = functions(text);
        let mut before = None;
        for (at, c) in text.char_indices() {
            if before.replace(c).is_some_and(|b| !ends_word(b)) {
                continue;
            }
            let word = word_at(&text[at..]);
            let after = &text[at + word.len()..];
            let is_name = !word.is_empty() && name_len(word) == word.len();
            if is_name && let Some(rest) = after.strip_prefix('=') {
                vars.assign(word, "", rest)?;
            } else if is_name && let Some(rest) = after.strip_prefix("+=") {
                vars.assign(word, &format!("${{{word}}}"), rest)?;
            } else if word == "for" {
                vars.bind_loop(after)?;
            } else if functions.contains(word) {
                vars.bind_args(after)?;
            }
        }
        Some(vars)
    }

    /// Each command of `text` that uses a variable, written out. `None` when
    /// that is too much to read; `bytes` counts it over several calls.
    pub(in crate::hitl) fn write_out(&self, text: &str, bytes: &mut usize) -> Option<Vec<String>> {
        let mut out = Vec::new();
        for command in commands(text) {
            let written = self.readings(command, usize::MAX, bytes)?;
            out.extend(written.into_iter().filter(|w| w != command));
        }
        Some(out)
    }

    /// `NAME=word` or `NAME=(words)`, where `rest` follows the `=` and `kept`
    /// is what `+=` puts in front.
    fn assign(&mut self, name: &str, kept: &str, rest: &str) -> Option<()> {
        if let Some(list) = rest.strip_prefix('(') {
            let list = start_of(list, MAX_EXPANSION);
            let words = list.split_once(')').map_or(list, |(words, _)| words);
            return self.bind(name, &format!("{kept} {words}"), false);
        }
        let word = next_word(rest).filter(|_| !rest.starts_with(is_blank));
        let raw = word.as_ref().map_or("", |w| w.raw);
        // In `bash -c 'A=push' x` the quote ends the script, not the value.
        if let Some(lead) = word.as_ref().and_then(|w| w.lead())
            && raw.starts_with(lead)
            && raw != lead
        {
            self.bind(name, &format!("{kept}{lead}"), false)?;
        }
        self.bind(name, &format!("{kept}{raw}"), false)
    }

    /// `for NAME in WORDS`, where `rest` follows the `for`.
    fn bind_loop(&mut self, rest: &str) -> Option<()> {
        let rest = rest.trim_start_matches(is_blank);
        let (name, rest) = rest.split_at(name_len(rest));
        let words = rest.trim_start_matches(is_blank).strip_prefix("in");
        let Some(mut rest) = words.filter(|_| !name.is_empty()) else {
            return Some(());
        };
        while let Some(word) = next_word(rest) {
            // `for c in $LIST` takes the words of the list one by one.
            self.bind(name, word.raw, word.raw.contains('$'))?;
            rest = word.rest;
        }
        Some(())
    }

    /// The words after a function's name are its `$1`, `$2`, … and `$@`.
    fn bind_args(&mut self, mut rest: &str) -> Option<()> {
        let mut args = Vec::new();
        while let Some(word) = next_word(rest).filter(|_| args.len() < MAX_ARGS) {
            // It only ends the options of `set`.
            if !(args.is_empty() && word.raw == "--") {
                args.push(word.raw);
            }
            rest = word.rest;
        }
        if args.is_empty() {
            return Some(());
        }
        for (at, raw) in (1..=9).zip(&args) {
            self.bind(&at.to_string(), raw, false)?;
        }
        self.bind(ALL_ARGS, &args.join(" "), false)
    }

    /// Adds what `raw`, a word as written, may hold. With `split`, each word
    /// in that as well.
    fn bind(&mut self, name: &str, raw: &str, split: bool) -> Option<()> {
        self.bindings += 1;
        if self.bindings > MAX_BINDINGS {
            return None;
        }
        let mut bytes = self.bytes;
        let written = self.readings(raw, MAX_DERIVED, &mut bytes)?;
        self.bytes = bytes;
        // The first reading holds the latest values, and goes last to be the
        // latest itself.
        for value in written.iter().rev().map(|w| unquoted(w)) {
            // The output of a command is a value nobody saw.
            if value.contains("$(") || value.contains('`') {
                continue;
            }
            let known = self.values.entry(name.to_string()).or_default();
            let words = value.split_whitespace().filter(|_| split);
            // Nothing sets a variable that is still in it, so it may be empty.
            let empty = emptied(&value)?;
            for v in words.chain([empty.as_str(), value.as_str()]) {
                if !known.iter().any(|k| k == v) {
                    known.push(v.to_string());
                }
            }
        }
        Some(())
    }

    /// `text` once for each combination of the values its variables have, and
    /// of having none: the line may never get to where it sets them. The
    /// latest values come first, and no more than `most` readings. Adds their
    /// length to `bytes`, and is `None` past [`MAX_BYTES`].
    fn readings(&self, text: &str, most: usize, bytes: &mut usize) -> Option<Vec<String>> {
        let mut used: Vec<(&str, &[String])> = Vec::new();
        for found in expansions(text) {
            let values = match self.values.get(found.name) {
                Some(values) => values.as_slice(),
                None if found.operator == Some('+') => SET_ELSEWHERE,
                None => continue,
            };
            if !used.iter().any(|(name, _)| *name == found.name) {
                used.push((found.name, values));
            }
        }
        // One more than its values: having none.
        let choices = |values: &[String]| values.len() + 1;
        let all = used
            .iter()
            .try_fold(1_usize, |n, (_, values)| n.checked_mul(choices(values)))
            .filter(|n| n.saturating_mul(text.len()) <= MAX_COMBINED);
        let each = used.iter().map(|(_, values)| choices(values)).max();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for at in 0..all.or(each).unwrap_or(1).min(most) {
            let mut step = 1;
            let mut picked = HashMap::new();
            for (name, values) in &used {
                if let Some(value) = values.iter().nth_back(at / step % choices(values)) {
                    picked.insert(*name, value.as_str());
                }
                if all.is_some() {
                    step *= choices(values);
                }
            }
            let written = fill(text, &picked)?;
            *bytes += written.len() + 1;
            if *bytes > MAX_BYTES {
                return None;
            }
            if seen.insert(written.clone()) {
                out.push(written);
            }
        }
        Some(out)
    }
}

/// `text` with each variable replaced by its value in `picked`. One without a
/// value may be empty, so inside a longer word it is left out. On its own, or
/// as the directory of a path, it is something nobody can read, and stays.
fn fill(text: &str, picked: &HashMap<&str, &str>) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(['$', '`']) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(found) = expansion(rest) else {
            out.push_str(&rest[..1]);
            rest = &rest[1..];
            continue;
        };
        let (written, mut after) = rest.split_at(found.len);
        let value = picked.get(found.name).copied();
        let is_alternative = found.operator == Some('+');
        let uses_word = match value {
            Some(v) => is_alternative || (found.skips_empty && v.is_empty()),
            None => !is_alternative,
        };
        match (found.word, value) {
            (Some(word), _) if uses_word => out.push_str(&fill(word, picked)?),
            (Some(_), _) if is_alternative => {}
            (_, Some(value)) => {
                // `"$@"` is several words: the quotes are not around them.
                if found.is_list
                    && let Some(quote @ ('"' | '\'')) = out.chars().next_back()
                    && let Some(unquoted) = after.strip_prefix(quote)
                {
                    out.pop();
                    after = unquoted;
                }
                out.push_str(value);
            }
            (_, None) if is_unreadable(&out, after) => out.push_str(written),
            (_, None) => {}
        }
        if out.len() > MAX_BYTES {
            return None;
        }
        rest = after;
    }
    out.push_str(rest);
    Some(out)
}

/// `text` with every variable in it empty.
fn emptied(text: &str) -> Option<String> {
    fill(text, &expansions(text).map(|e| (e.name, "")).collect())
}

struct Expansion<'a> {
    /// Empty when the value is not one of a variable: `$(…)`, `${#x}`.
    name: &'a str,
    /// `-` in `${name-word}`: the word when the variable is not set. `=` sets
    /// it to the word as well. `+`: the word when it is set, else nothing.
    operator: Option<char>,
    /// The `word` behind an operator.
    word: Option<&'a str>,
    /// `${name:-word}`: with the colon an empty value counts as not set.
    skips_empty: bool,
    /// Several words, even between quotes: `$@`, `${name[@]}`.
    is_list: bool,
    /// How much of the text it is.
    len: usize,
}

/// The expansion `text` starts with.
fn expansion(text: &str) -> Option<Expansion<'_>> {
    let found = |name, len| Expansion {
        name,
        operator: None,
        word: None,
        skips_empty: false,
        is_list: name == ALL_ARGS,
        len,
    };
    if let Some(rest) = text.strip_prefix('`') {
        let end = rest.bytes().take(MAX_EXPANSION).position(|b| b == b'`')?;
        // What stands inside is written out where it is.
        return (!rest[..end].contains('$')).then(|| found("", end + 2));
    }
    let rest = text.strip_prefix('$')?;
    match rest.chars().next()? {
        '(' => {
            let end = closing(rest, b'(', b')')?;
            (!rest[..end].contains('$')).then(|| found("", end + 2))
        }
        '{' => {
            let end = closing(rest, b'{', b'}')?;
            let inner = &rest[1..end];
            let (name, after) = match name_len(inner) {
                0 => inner.split_at(usize::from(inner.starts_with(is_special))),
                len => inner.split_at(len),
            };
            let whole = found(all_args(name), end + 2);
            let tail = after.trim_start_matches(':');
            let operator = tail.chars().next().filter(|c| matches!(c, '-' | '=' | '+'));
            Some(Expansion {
                operator,
                word: operator.map(|_| &tail[1..]),
                skips_empty: tail.len() < after.len(),
                is_list: whole.is_list || after.starts_with("[@]") || after.starts_with("[*]"),
                ..whole
            })
        }
        c if is_special(c) => Some(found(all_args(&rest[..1]), 2)),
        _ => match name_len(rest) {
            0 => None,
            len => Some(found(&rest[..len], len + 1)),
        },
    }
}

/// Every expansion in `text`, those inside another one too.
fn expansions(text: &str) -> impl Iterator<Item = Expansion<'_>> {
    text.match_indices('$')
        .filter_map(|(at, _)| expansion(&text[at..]))
}

/// `$1`, `$@`, `$?` and the like: one character after the `$`.
fn is_special(c: char) -> bool {
    c.is_ascii_digit() || matches!(c, '@' | '*' | '#' | '?' | '-' | '$' | '!')
}

fn all_args(name: &str) -> &str {
    if name == "*" { ALL_ARGS } else { name }
}

/// How much of the start of `s` is a variable's name.
fn name_len(s: &str) -> usize {
    if s.starts_with(|c: char| c.is_ascii_digit()) {
        return 0;
    }
    s.find(|c: char| c != '_' && !c.is_ascii_alphanumeric())
        .unwrap_or(s.len())
}

/// Where the bracket `text` starts with is closed.
fn closing(text: &str, open: u8, close: u8) -> Option<usize> {
    let mut depth = 0;
    text.bytes().take(MAX_EXPANSION).position(|b| {
        depth += usize::from(b == open);
        depth -= usize::from(b == close);
        depth == 0
    })
}

/// The names `text` defines functions under, and `set`.
fn functions(text: &str) -> HashSet<&str> {
    let short = text.match_indices("()").map(|(at, _)| {
        let head = text[..at].trim_end_matches(is_blank);
        &head[head.rfind(ends_word).map_or(0, |i| i + 1)..]
    });
    let long = text
        .match_indices("function ")
        .map(|(at, keyword)| word_at(text[at + keyword.len()..].trim_start_matches(is_blank)));
    short
        .chain(long)
        .filter(|name| !name.is_empty())
        .chain([SET])
        .collect()
}

/// What stands at the start of `text`, up to where a name ends.
fn word_at(text: &str) -> &str {
    let end = text.find(|c| ends_word(c) || matches!(c, '=' | '+' | '$'));
    &text[..end.unwrap_or(text.len())]
}

/// May a word start after `c`, inside quotes too?
fn ends_word(c: char) -> bool {
    is_blank(c)
        || matches!(
            c,
            '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>' | '{' | '}' | '`' | '"' | '\''
        )
}

/// Is what stands between the two a word of its own, quotes aside, or the
/// directory a path starts with?
fn is_unreadable(before: &str, after: &str) -> bool {
    let is_edge = |c: Option<char>| {
        c.is_none_or(|c| is_blank(c) || matches!(c, '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>'))
    };
    is_edge(before.trim_end_matches(['"', '\'']).chars().next_back())
        && (after.starts_with('/') || is_edge(after.trim_start_matches(['"', '\'']).chars().next()))
}

/// `text` cut after each `;` and newline outside quotes, but not behind a
/// `|`. A quote that a comment leaves open only makes a piece longer.
fn commands(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut quote = None;
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        match (quote, c) {
            (Some(q), c) if q == c => quote = None,
            (None | Some('"'), '\\') => {
                chars.next();
            }
            (None, '"' | '\'') => quote = Some(c),
            (None, ';' | '\n') if !text[start..at].trim_end_matches(is_blank).ends_with('|') => {
                out.push(&text[start..=at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    out.push(&text[start..]);
    out
}

/// What bash stores for `raw`: the word without its quotes. Those inside
/// other quotes stay.
fn unquoted(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut quote = None;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if q == c => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            (None | Some('"'), '\\') => out.extend(chars.next().filter(|n| *n != '\n')),
            // `$'…'`: the `$` belongs to the quote.
            (None, '$') if matches!(chars.peek(), Some('"' | '\'')) => {}
            (_, c) => out.push(c),
        }
    }
    out
}

/// The first `max` characters of `text`.
fn start_of(text: &str, max: usize) -> &str {
    text.char_indices()
        .nth(max)
        .map_or(text, |(at, _)| &text[..at])
}

#[cfg(test)]
mod tests;
