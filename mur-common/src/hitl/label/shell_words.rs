//! Splits a shell command into simple commands and words, for labels only.
//!
//! `dest::tokenize` refuses a line it cannot fully model, which is right for
//! a grant and useless for a label: those are the lines a human is asked
//! about. This reader takes any text and says, word by word, whether what it
//! read is what the command will receive.
//!
//! Every scan here is linear in the text, because a label is built while the
//! approval waits.

use crate::hitl::dest::is_blank;

/// One word, quotes removed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Word {
    pub(super) text: String,
    /// Some part was quoted or escaped.
    pub(super) quoted: bool,
    /// Holds an expansion, so `text` is not the value the command receives.
    pub(super) unknown: bool,
    /// May become several words, or none (`$X`, `*`, `{a,b}`).
    pub(super) splits: bool,
    /// Holds an unquoted `{`, which a `,` or `..` turns into an expansion.
    brace: bool,
}

/// One simple command, without its redirections.
#[derive(Debug, Default)]
pub(super) struct Command<'a> {
    pub(super) words: Vec<Word>,
    /// Bodies of `$(…)`, backticks and `<(…)`: scripts of their own.
    pub(super) substitutions: Vec<&'a str>,
    /// Here-documents and here-strings it reads.
    pub(super) stdin: Vec<String>,
    /// Not a command: the text could be split in another way, so commands may
    /// be missing. Always the last entry.
    pub(super) misread: bool,
}

struct Heredoc {
    owner: usize,
    tag: String,
    /// The shell passes the body on without expanding it.
    quoted: bool,
    strip_tabs: bool,
    /// Opened inside `((` or `[`, where `<<` is a shift: `((x=1<<E))`.
    may_be_shift: bool,
}

pub(super) fn parse(text: &str) -> Vec<Command<'_>> {
    let mut reader = Reader {
        text,
        ..Reader::default()
    };
    reader.run();
    reader.done
}

/// What the word being read is for.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Role {
    #[default]
    Argument,
    RedirectTarget,
    HereString,
}

#[derive(Default)]
struct Reader<'a> {
    text: &'a str,
    at: usize,
    word: Option<Word>,
    role: Role,
    command: Command<'a>,
    done: Vec<Command<'a>>,
    heredocs: Vec<Heredoc>,
    /// The current command opened a heredoc, so it exists without words too.
    has_heredoc: bool,
    /// A `"` or a heredoc was never closed: later ones are read as plain
    /// text instead of being searched for again.
    unclosed_quote: bool,
    unclosed_heredoc: bool,
    /// Parentheses open since a `((`, and open unquoted `[`.
    arithmetic: usize,
    brackets: usize,
    /// See [`Command::misread`].
    misread: bool,
}

impl<'a> Reader<'a> {
    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += c.len_utf8();
        Some(c)
    }

    fn word(&mut self) -> &mut Word {
        self.word.get_or_insert_default()
    }

    fn run(&mut self) {
        while let Some(c) = self.bump() {
            match c {
                '\'' => self.single_quoted(),
                '"' => self.double_quoted(),
                '\\' => match self.bump() {
                    // A continued line: bash deletes both characters.
                    Some('\n') => {}
                    Some(n) => {
                        self.word().quoted = true;
                        self.word().text.push(n);
                    }
                    None => self.word().unknown = true,
                },
                '$' if self.peek() == Some('\'') => self.ansi_quoted(),
                '$' if self.peek() == Some('"') => {}
                '$' | '`' => {
                    let s = &self.text[self.at - 1..];
                    let len = self.expansion(s);
                    self.word().splits = true;
                    self.at += len - 1;
                }
                '#' if self.word.is_none() => {
                    self.at += self.rest().find('\n').unwrap_or(self.rest().len());
                }
                '<' | '>' if self.peek() == Some('(') => {
                    self.bump();
                    self.substitution(')');
                    self.word().unknown = true;
                }
                '&' if self.peek() == Some('>') => self.end_word(),
                '<' if self.rest().starts_with("<<") => {
                    self.at += 2;
                    self.end_word();
                    self.role = Role::HereString;
                }
                '<' if self.peek() == Some('<') => {
                    self.bump();
                    self.drop_descriptor();
                    self.heredoc();
                }
                '<' | '>' => {
                    self.drop_descriptor();
                    while matches!(self.peek(), Some('>' | '&' | '|')) {
                        self.bump();
                    }
                    self.role = Role::RedirectTarget;
                }
                ';' | '|' | '&' | '(' | ')' => {
                    match c {
                        '(' if self.arithmetic > 0 || self.peek() == Some('(') => {
                            self.arithmetic += 1;
                        }
                        ')' => self.arithmetic = self.arithmetic.saturating_sub(1),
                        _ => {}
                    }
                    self.end_command();
                }
                '\n' => {
                    self.end_command();
                    self.take_heredocs();
                }
                c if is_blank(c) => self.end_word(),
                c => {
                    match c {
                        '[' => self.brackets += 1,
                        ']' => self.brackets = self.brackets.saturating_sub(1),
                        _ => {}
                    }
                    let word = self.word();
                    word.text.push(c);
                    word.brace |= c == '{';
                    if matches!(c, '*' | '?' | '[') || (word.brace && matches!(c, ',' | '.')) {
                        word.unknown = true;
                        word.splits = true;
                    }
                }
            }
        }
        self.end_command();
        if self.misread {
            self.done.push(Command {
                misread: true,
                ..Command::default()
            });
        }
    }

    /// [`closing`], noting when bash may see another end.
    fn closing(&mut self, s: &str, close: char) -> Option<usize> {
        let (end, sure) = closing(s, close);
        self.misread |= !sure;
        end
    }

    fn single_quoted(&mut self) {
        let rest = self.rest();
        self.word().quoted = true;
        match rest.find('\'') {
            Some(end) => {
                self.word().text.push_str(&rest[..end]);
                self.at += end + 1;
            }
            None => self.word().unknown = true,
        }
    }

    /// `$'…'`. The common escapes are decoded; for any other the word holds a
    /// `$`, so a script read from it is not taken literally there either.
    fn ansi_quoted(&mut self) {
        self.bump();
        let rest = self.rest();
        let mut escaped = false;
        let end = rest.find(|c| {
            let ends = c == '\'' && !escaped;
            escaped = c == '\\' && !escaped;
            ends
        });
        self.at += end.map_or(0, |e| e + 1);
        let word = self.word();
        word.quoted = true;
        word.unknown |= end.is_none();
        let mut body = rest[..end.unwrap_or(0)].chars();
        while let Some(c) = body.next() {
            if c != '\\' {
                word.text.push(c);
                continue;
            }
            match body.next() {
                Some('n') => word.text.push('\n'),
                Some('t') => word.text.push('\t'),
                Some(n @ ('\\' | '\'' | '"')) => word.text.push(n),
                _ => {
                    word.unknown = true;
                    word.text.push('$');
                }
            }
        }
    }

    fn double_quoted(&mut self) {
        let rest = self.rest();
        self.word().quoted = true;
        let end = if self.unclosed_quote {
            None
        } else {
            self.closing(rest, '"')
        };
        let Some(end) = end else {
            self.unclosed_quote = true;
            self.word().unknown = true;
            return;
        };
        self.at += end + 1;
        let body = &rest[..end];
        let mut i = 0;
        while let Some(c) = body[i..].chars().next() {
            i += c.len_utf8();
            match c {
                '\\' => {
                    let next = body[i..].chars().next();
                    i += next.map_or(0, char::len_utf8);
                    match next {
                        Some('\n') | None => {}
                        Some(n @ ('$' | '`' | '"' | '\\')) => self.word().text.push(n),
                        Some(n) => self.word().text.extend(['\\', n]),
                    }
                }
                '$' | '`' => {
                    let s = &body[i - 1..];
                    let len = self.expansion(s);
                    // `"$@"` and `"${a[@]}"` are the quoted forms that split.
                    self.word().splits |= s[..len].contains('@') || s[len..].starts_with('@');
                    i += len - 1;
                }
                c => self.word().text.push(c),
            }
        }
    }

    /// Read the expansion `s` starts with and return its length. A bare
    /// `$name` counts as one character; the name follows as plain text.
    fn expansion(&mut self, s: &'a str) -> usize {
        self.word().unknown = true;
        let (skip, close) = if s.starts_with("$(") {
            (2, ')')
        } else if s.starts_with('`') {
            (1, '`')
        } else if s.starts_with("${") {
            (2, '}')
        } else {
            self.word().text.push('$');
            return 1;
        };
        let body = &s[skip..];
        let end = self.closing(body, close);
        let body = &body[..end.unwrap_or(body.len())];
        if close == '}' {
            self.word().text.push_str(&s[..skip + body.len()]);
            push_substitutions(body, &mut self.command.substitutions);
        } else {
            self.command.substitutions.push(body);
            self.word().text.push('$');
        }
        skip + body.len() + end.map_or(0, |_| close.len_utf8())
    }

    /// The body of a substitution whose opening was just read.
    fn substitution(&mut self, close: char) {
        let rest = self.rest();
        let end = self.closing(rest, close);
        self.command
            .substitutions
            .push(&rest[..end.unwrap_or(rest.len())]);
        self.at += end.map_or(rest.len(), |e| e + close.len_utf8());
    }

    /// The `2` of `2>` is not an argument.
    fn drop_descriptor(&mut self) {
        let is_descriptor = |w: &Word| {
            !w.quoted && !w.text.is_empty() && w.text.chars().all(|c| c.is_ascii_digit())
        };
        if self.word.as_ref().is_some_and(is_descriptor) {
            self.word = None;
        }
        self.end_word();
    }

    /// The tag after `<<`; its body starts after the next newline.
    fn heredoc(&mut self) {
        let strip_tabs = self.peek() == Some('-');
        if strip_tabs {
            self.bump();
        }
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.bump();
        }
        let mut tag = String::new();
        let mut quoted = false;
        let mut quote = None;
        while let Some(c) = self.peek() {
            let ends = is_blank(c) || matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')');
            if c == '\n' || (quote.is_none() && ends) {
                break;
            }
            self.bump();
            quoted |= matches!(c, '\'' | '"' | '\\');
            match (quote, c) {
                (Some(q), _) if q == c => quote = None,
                (None, '\'' | '"') => quote = Some(c),
                (None, '\\') => tag.extend(self.bump()),
                _ => tag.push(c),
            }
        }
        self.heredocs.push(Heredoc {
            owner: self.done.len(),
            tag,
            quoted,
            strip_tabs,
            may_be_shift: self.arithmetic > 0 || self.brackets > 0,
        });
        self.has_heredoc = true;
    }

    /// Lift out the bodies announced on the line that just ended. One that
    /// never ends, or that may not be a heredoc at all, stays in the text and
    /// is read as commands.
    fn take_heredocs(&mut self) {
        for doc in std::mem::take(&mut self.heredocs) {
            if self.unclosed_heredoc {
                return;
            }
            let rest = self.rest();
            let mut start = 0;
            let end = rest.split_inclusive('\n').find_map(|line| {
                let body_end = start;
                start += line.len();
                let line = line.strip_suffix('\n').unwrap_or(line);
                let line = if doc.strip_tabs {
                    line.trim_start_matches('\t')
                } else {
                    line
                };
                (line == doc.tag).then_some(body_end)
            });
            let Some(end) = end else {
                self.unclosed_heredoc = true;
                return;
            };
            if doc.may_be_shift {
                self.misread = true;
                continue;
            }
            let body = &rest[..end];
            self.at += start;
            let Some(owner) = self.done.get_mut(doc.owner) else {
                continue;
            };
            if !doc.quoted {
                push_substitutions(body, &mut owner.substitutions);
            }
            owner.stdin.push(body.to_string());
        }
    }

    fn end_word(&mut self) {
        let Some(word) = self.word.take() else {
            return;
        };
        match std::mem::take(&mut self.role) {
            Role::Argument => self.command.words.push(word),
            Role::RedirectTarget => {}
            Role::HereString => self.command.stdin.push(word.text),
        }
    }

    fn end_command(&mut self) {
        self.end_word();
        self.role = Role::Argument;
        let command = std::mem::take(&mut self.command);
        let has_heredoc = std::mem::take(&mut self.has_heredoc);
        let empty = command.words.is_empty()
            && command.substitutions.is_empty()
            && command.stdin.is_empty();
        if has_heredoc || !empty {
            self.done.push(command);
        }
    }
}

/// The substitutions the shell runs inside `body`, an unquoted heredoc or the
/// inside of a `${…}`.
fn push_substitutions<'a>(body: &'a str, out: &mut Vec<&'a str>) {
    let mut at = 0;
    while let Some(c) = body[at..].chars().next() {
        let rest = &body[at..];
        let (skip, close) = match c {
            '\\' => {
                at += 1 + rest[1..].chars().next().map_or(0, char::len_utf8);
                continue;
            }
            '`' => (1, '`'),
            '$' if rest.starts_with("$(") => (2, ')'),
            _ => {
                at += c.len_utf8();
                continue;
            }
        };
        let inner = &rest[skip..];
        let end = closing(inner, close).0.unwrap_or(inner.len());
        out.push(&inner[..end]);
        at = (at + skip + end + 1).min(body.len());
    }
}

/// Offset in `s` of the `close` that ends what was opened just before it,
/// past any quotes and expansions nested inside. The flag is false when a
/// `'` stands in a double-quoted `${…}`: bash takes it for a quote in
/// `"${x#'}'}"` and for itself in `"${x:-'}"`. It is read as itself.
fn closing(s: &str, close: char) -> (Option<usize>, bool) {
    let mut sure = true;
    // What is open, and whether double quotes apply inside it.
    let mut open = vec![(close, close == '"')];
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let Some(&(inside, quoted)) = open.last() else {
            break;
        };
        if c == inside {
            open.pop();
            if open.is_empty() {
                return (Some(i), sure);
            }
            continue;
        }
        match (inside, c) {
            ('\'', _) => {}
            (_, '\\') => {
                chars.next();
            }
            ('`', _) => {}
            (_, '$') => {
                let opened = match chars.peek() {
                    // A command starts its own quoting.
                    Some((_, '(')) => (')', false),
                    Some((_, '{')) => ('}', quoted),
                    Some((_, '[')) => (']', quoted),
                    _ => continue,
                };
                chars.next();
                open.push(opened);
            }
            (_, '`') => open.push((c, false)),
            (_, '"') => open.push((c, true)),
            ('}' | ']', '\'') if quoted => sure = false,
            (')' | '}' | ']', '\'') => open.push((c, false)),
            (')', '(') => open.push((')', false)),
            (']', '[') => open.push((']', quoted)),
            _ => {}
        }
    }
    (None, sure)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(cmd: &str) -> Vec<Vec<String>> {
        parse(cmd)
            .into_iter()
            .map(|c| c.words.into_iter().map(|w| w.text).collect())
            .collect()
    }

    #[track_caller]
    fn reads(cmd: &str, want: &[&[&str]]) {
        assert_eq!(texts(cmd), want, "{cmd:?}");
    }

    #[test]
    fn words_are_joined_the_way_bash_joins_them() {
        reads(
            "ssh good.com\\\n.evil.com ls",
            &[&["ssh", "good.com.evil.com", "ls"]],
        );
        reads("ssh 'good.com'.evil.com", &[&["ssh", "good.com.evil.com"]]);
        reads("s\"s\"h \\h", &[&["ssh", "h"]]);
        reads("X='a b' ssh h", &[&["X=a b", "ssh", "h"]]);
        reads("a \"b \\\"c\\\" \\d\"", &[&["a", "b \"c\" \\d"]]);
    }

    #[test]
    fn operators_and_comments_end_a_command() {
        reads(
            "a b;c|d&&e # f\ng",
            &[&["a", "b"], &["c"], &["d"], &["e"], &["g"]],
        );
        reads("(a; b)", &[&["a"], &["b"]]);
        reads("a b#c", &[&["a", "b#c"]]);
    }

    #[test]
    fn redirections_are_not_arguments() {
        reads("</dev/null ssh h 2>&1 >f", &[&["ssh", "h"]]);
        reads("a &>f b", &[&["a", "b"]]);
        reads("a > f 2 b", &[&["a", "2", "b"]]);
    }

    #[test]
    fn expansions_are_marked() {
        let word = |cmd: &str| parse(cmd)[0].words[0].clone();
        let flags = |cmd: &str| (word(cmd).unknown, word(cmd).splits);
        assert_eq!(flags("a"), (false, false));
        assert_eq!(flags("'$X*'"), (false, false));
        assert_eq!(flags("\\$X"), (false, false));
        assert_eq!(flags("$X"), (true, true));
        assert_eq!(flags("\"$X\""), (true, false));
        assert_eq!(flags("\"$@\""), (true, true));
        assert_eq!(flags("\"${a[@]}\""), (true, true));
        assert_eq!(flags("a*"), (true, true));
        assert_eq!(flags("{a,b}"), (true, true));
        assert_eq!(flags("-I{}"), (false, false));
        assert_eq!(flags("$'\\x61'"), (true, false));
        assert_eq!(flags("$'a'"), (false, false));
        assert_eq!(word("$'a\\n\\'b'").text, "a\n'b");
    }

    #[test]
    fn substitutions_are_commands_of_their_own() {
        let s = parse("a \"$(b \"$(c)\" ')')\" `d` <(e) x");
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].substitutions, ["b \"$(c)\" ')'", "d", "e"]);
        assert_eq!(s[0].words.last().unwrap().text, "x");
        // An unquoted heredoc is expanded before it is passed on.
        let s = parse("cat <<E\n\\$(a) $(b) `c`\nE\ncat <<'E'\n$(d)\nE");
        assert_eq!(s[0].substitutions, ["b", "c"]);
        assert_eq!(s[1].substitutions, [""; 0]);
        assert_eq!(parse("${x:-$(a)}")[0].substitutions, ["a"]);
    }

    #[test]
    fn stdin_is_lifted_out_with_its_reader() {
        let s = parse("x; a <<'E' | b <<-F\ndon't\n E\nE\n\tf\n\tF\nc <<< 'd e'");
        let stdin: Vec<_> = s.iter().map(|c| c.stdin.concat()).collect();
        assert_eq!(stdin, ["", "don't\n E\n", "\tf\n", "d e"]);
        reads("a <<E\nb\nE\nc", &[&["a"], &["c"]]);
        // Never closed: read on as commands rather than hide them.
        reads("a <<E\nb c", &[&["a"], &["b", "c"]]);
    }

    #[test]
    fn an_unclosed_quote_does_not_hide_the_rest() {
        reads("don't; a b", &[&["dont"], &["a", "b"]]);
        reads("x \"y; a b", &[&["x", "y"], &["a", "b"]]);
    }

    #[test]
    fn only_blanks_and_newlines_separate_words() {
        for c in ['\r', '\u{a0}', '\u{3000}', '\x0b', '\x0c'] {
            let word = format!("x{c}#");
            reads(&format!("a {word}; b"), &[&["a", &word], &["b"]]);
            // The tag is `E` and the character after it.
            let cmd = format!("a <<E{c}\nx\nE\ny\nE{c}\nb");
            reads(&cmd, &[&["a"], &["b"]]);
        }
    }

    #[test]
    fn a_shift_does_not_hide_the_next_lines() {
        for shift in [
            "((x=1<<E))",
            "((x=(1+(2))<<E))",
            "for ((i=1<<E;i;i--)); do :; done",
            "echo $[1<<E ]",
            "a[1<<E ]=5",
            "a=([1<<E ]=5)",
        ] {
            let cmd = format!("{shift}\nssh h\nE");
            let s = parse(&cmd);
            assert!(
                s.iter()
                    .any(|c| c.words.len() == 2 && c.words[1].text == "h")
            );
            assert!(s.last().unwrap().misread, "{shift:?}");
        }
        // Nothing to hide without a line that reads as the tag.
        assert!(parse("((x=1<<4))\nssh h").iter().all(|c| !c.misread));
        // A heredoc after the shift is still one.
        let s = parse("((x=1<<4)); a[0]=1; cat <<E\nb c\nE\nd");
        assert_eq!(s.last().unwrap().words[0].text, "d");
        assert!(s.iter().all(|c| !c.misread));
    }

    #[test]
    fn quotes_nested_in_an_expansion_do_not_hide_the_rest() {
        for cmd in ["echo \"${x:-\"'\"}\"; b; '", "echo \"$[\"'\"]\"; b; '"] {
            let s = parse(cmd);
            assert_eq!(s[1].words[0].text, "b", "{cmd:?}");
            assert!(s.iter().all(|c| !c.misread), "{cmd:?}");
        }
        // Whether this `'` quotes depends on the operator.
        assert!(parse("echo \"${x#'}\"'}\"; b").last().unwrap().misread);
        assert!(parse("echo $(c \"${x:-'}\"); b").last().unwrap().misread);
        assert!(parse("echo \"${x:-${y:-'}}\"; b").last().unwrap().misread);
        assert!(!parse("echo \"it's ${x:-a}\"").last().unwrap().misread);
    }

    #[test]
    fn hostile_nesting_is_read_in_linear_time() {
        for part in [
            "\"$(", "$(", "`", "\"", "'", "<<E\n", "${", "(", "\\", "<(", "((1<<E\n", "a[1<<E\n",
            "\"${x:-'", "\"$[",
        ] {
            parse(&part.repeat(100_000));
        }
    }
}
