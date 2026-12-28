//! A command without the text bash does not read as commands.

use std::collections::HashMap;

use super::WORD_END;
use crate::hitl::dest::is_blank;
use crate::hitl::heredoc_data::delimiter;

/// Which `<<` [`without_prose`] takes for a heredoc.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Heredocs {
    /// Every one outside single quotes.
    Any,
    /// Only one where a command may stand. The rest (`$((1<<n))`, `"<<E "`)
    /// are written `< <`, so that a later scan does not skip the lines after
    /// them either.
    Proven,
}

/// `cmd` without its comments and heredocs (operator, body and terminator),
/// or `None` when that changes nothing. Bash reads neither as commands, so
/// the apostrophe of a `# don't` opens no quote there; to a scan that tracks
/// quotes it would hide every command after it.
pub(super) fn without_prose(cmd: &str, heredocs: Heredocs) -> Option<String> {
    let proven = heredocs == Heredocs::Proven;
    let mut out = String::with_capacity(cmd.len());
    let mut rest = cmd;
    let mut quote: Option<char> = None;
    let mut open = Open::default();
    let mut pending: Vec<(String, bool)> = Vec::new();
    let mut lines: Option<Lines> = None;
    // Only there does a `#` start a comment: not in `a\ #b`.
    let mut at_word_start = true;
    while let Some(c) = rest.chars().next() {
        // A `$(…)` inside double quotes may hold a heredoc of its own.
        if quote != Some('\'') && rest.starts_with("<<") {
            let after = rest.trim_start_matches('<');
            let run = rest.len() - after.len();
            if proven && (quote.is_some() || open.is_value()) {
                out.push_str(&"< ".repeat(run));
                rest = after;
                at_word_start = false;
                continue;
            }
            if let Some(word) = rest.strip_prefix("<<<") {
                out.push_str("<<<");
                rest = word;
                at_word_start = true;
                continue;
            }
            let dash = after.starts_with('-');
            let word = after[usize::from(dash)..].trim_start_matches([' ', '\t']);
            if let Some((delim, _, len)) = delimiter(word) {
                pending.push((delim, dash));
                rest = &word[len..];
                continue;
            }
        }
        if quote.is_none() && c == '#' && at_word_start {
            rest = &rest[rest.find('\n').unwrap_or(rest.len())..];
            continue;
        }
        if proven && let Some((len, starts_word)) = open.step(rest, &mut quote) {
            out.push_str(&rest[..len]);
            rest = &rest[len..];
            at_word_start = starts_word;
            continue;
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
        let was_at_word_start = at_word_start;
        at_word_start = quote.is_none() && (is_blank(c) || c == '\n' || WORD_END.contains(&c));
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '\'') if open.keeps_apostrophe() => {}
            (None, '"' | '\'') => quote = Some(c),
            (None | Some('"'), '\\') => {
                if let Some(next) = rest.chars().next() {
                    // A continued line joins what is on both sides of it.
                    at_word_start = next == '\n' && was_at_word_start;
                    out.push(next);
                    rest = &rest[next.len_utf8()..];
                }
            }
            (None | Some('"'), '\n') => {
                for (delim, dash) in pending.drain(..) {
                    // No terminator: not a heredoc (`$((1<<n))`), or not one
                    // whose end is known. What follows stays.
                    let at = cmd.len() - rest.len();
                    let lines = lines.get_or_insert_with(|| Lines::new(cmd));
                    if let Some(start) = lines.terminator(at, &delim, dash) {
                        let last = &cmd[start..];
                        rest = &last[last.find('\n').map_or(last.len(), |i| i + 1)..];
                    }
                }
            }
            _ => {}
        }
    }
    (out != cmd).then_some(out)
}

/// Something opened and not yet closed.
struct Frame {
    close: char,
    /// Holds a value (`$((…))`, `${…}`, `a[…]`), where `<<` is no heredoc,
    /// rather than commands.
    value: bool,
    /// Part of a word, which goes on after it: `$(a)#b` holds no comment.
    in_word: bool,
    /// The quote it stands in. Inside, quoting starts over.
    quote: Option<char>,
}

#[derive(Default)]
struct Open(Vec<Frame>);

impl Open {
    fn is_value(&self) -> bool {
        self.0.last().is_some_and(|f| f.value)
    }

    /// In `"${x:-it's}"` the `'` is an ordinary character.
    fn keeps_apostrophe(&self) -> bool {
        self.0.last().is_some_and(|f| f.value && f.quote.is_some())
    }

    /// If `rest` starts with something that opens or closes a frame, follow it
    /// and return its length and whether a word may start after it.
    fn step(&mut self, rest: &str, quote: &mut Option<char>) -> Option<(usize, bool)> {
        if *quote == Some('\'') {
            return None;
        }
        let c = rest.chars().next()?;
        let closes = self.0.last().is_some_and(|f| f.close == c);
        if closes && (quote.is_none() || c == '`') {
            let frame = self.0.pop()?;
            *quote = frame.quote;
            return Some((c.len_utf8(), !frame.in_word));
        }
        let is_value = self.is_value();
        // Opening text, closing character, and what is inside.
        let (text, close, value) = [
            ("$((", ')', true),
            ("$(", ')', false),
            ("${", '}', true),
            ("$[", ']', true),
            ("`", '`', false),
            ("((", ')', true),
            ("(", ')', is_value),
            ("[", ']', true),
        ]
        .into_iter()
        .find(|(text, ..)| rest.starts_with(text))?;
        let in_word = !text.starts_with('(');
        if quote.is_some() && !text.starts_with(['$', '`']) {
            return None;
        }
        for _ in 0..text.matches('(').count().max(1) {
            self.0.push(Frame {
                close,
                value,
                in_word,
                quote: quote.take(),
            });
        }
        Some((text.len(), !value))
    }
}

/// Where each line of a command starts, by its text. Looking a terminator up
/// here instead of scanning for it keeps a command full of `<<` that never
/// end from taking quadratic time.
struct Lines<'a> {
    exact: HashMap<&'a str, Vec<usize>>,
    /// Without leading tabs, as `<<-` compares them.
    untabbed: HashMap<&'a str, Vec<usize>>,
}

impl<'a> Lines<'a> {
    fn new(cmd: &'a str) -> Self {
        let mut lines = Self {
            exact: HashMap::new(),
            untabbed: HashMap::new(),
        };
        let mut start = 0;
        for line in cmd.split('\n') {
            lines.exact.entry(line).or_default().push(start);
            let untabbed = line.trim_start_matches('\t');
            lines.untabbed.entry(untabbed).or_default().push(start);
            start += line.len() + 1;
        }
        lines
    }

    /// Start of the first line at or after `from` that ends a heredoc.
    fn terminator(&self, from: usize, delim: &str, dash: bool) -> Option<usize> {
        let lines = if dash { &self.untabbed } else { &self.exact };
        let starts = lines.get(delim)?;
        starts.get(starts.partition_point(|&s| s < from)).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::Heredocs::{Any, Proven};
    use super::without_prose;
    use crate::hitl::quoting::readings;

    #[test]
    fn drops_comments_and_heredocs() {
        for (cmd, want) in [
            ("# don't\nls", "\nls"),
            ("ls # don't", "ls "),
            ("cat > f <<'E F'\ndon't\nE F\nls", "cat > f \nls"),
            ("cat <<A <<-B\nit's\nA\n\tB\nls", "cat  \nls"),
            ("echo \"$(cat <<'E'\nsay \"\nE\n)\"", "echo \"$(cat \n)\""),
            ("E\ncat <<E\na\nE\nb\nE", "E\ncat \nb\nE"),
            ("cat <<E\n\tE\nE", "cat \n"),
            ("cat <<-E\n\tE\nE", "cat \nE"),
            ("cat <<E <<E\na\nE\nb\nE\nc", "cat  \nc"),
            ("a \\\n#; b", "a \\\n"),
            ("a;#; b", "a;"),
            ("(#; b", "("),
        ] {
            for heredocs in [Any, Proven] {
                let got = without_prose(cmd, heredocs);
                assert_eq!(got.as_deref(), Some(want), "{cmd:?}");
            }
        }
        for cmd in [
            "echo 'a # b' \"c # d\" e#f $# ${#x} \\# g",
            "cat <<< \"don't\"",
            "echo '<<E'\nls\nE",
            // Bash starts no comment in the middle of a word.
            "a\\ #; b",
            "a\u{a0}#; b",
            "a\r#; b",
            "a\\\n#; b",
            "''#; b",
        ] {
            for heredocs in [Any, Proven] {
                assert_eq!(without_prose(cmd, heredocs), None, "{cmd:?}");
            }
        }
        assert_eq!(without_prose("a $(b)#; c", Proven), None);
    }

    /// Bash finds no heredoc here and runs the second line.
    #[test]
    fn a_false_heredoc_keeps_its_lines() {
        for head in [
            "echo $((1<<n))",
            "echo $(( (1+2)<<n))",
            "((x=1<<n))",
            "echo $[1<<n ]",
            "a[1<<n ]=2",
            "echo ${x:-<<n }",
            "echo \"<<n \"",
            "echo \"$(a \"<<n \")\"",
            "echo \"$(a) <<n \"",
            "echo \"it's ${x:-it's} <<n \"",
        ] {
            let got = without_prose(&format!("{head}\neval $X\nn"), Proven);
            let want = format!("{}\neval $X\nn", head.replace("<<", "< < "));
            assert_eq!(got, Some(want), "{head:?}");
        }
    }

    /// Scanning ahead for each of these would take hours.
    #[test]
    fn unclosed_heredocs_are_read_in_linear_time() {
        const COUNT: usize = 200_000;
        for part in ["<<A\n", "<<-A\n\tB\n", "$((1<<A\n", "\"$(<<A\n"] {
            readings(&part.repeat(COUNT));
        }
        let distinct: String = (0..COUNT).map(|i| format!("<<A{i}\n")).collect();
        readings(&distinct);
    }
}
