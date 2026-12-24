//! Reading a command's words the way bash does after quote removal.
//!
//! Bash runs `sudo` for `\sudo`, `s"u"do` and `su\⏎do` alike. The deny-lists
//! compare words as text, so each one also reads the command through
//! [`stripped`] or [`readings`]. Those are EXTRA readings, always taken
//! together with the text as written, so they can only raise a tier: a wrong
//! guess about where a quote ends costs a prompt, never hides a word.
//!
//! What this does not cover: a word built by an expansion (`{sudo,id}`,
//! `$'\x73udo'`, `/usr/bin/sud?`). Quote removal does not produce those.

use super::heredoc_data::{delimiter, terminator};

/// Characters that end a word outside quotes.
const WORD_END: &[char] = &[';', '&', '|', '(', ')', '<', '>'];

/// `text` with every quote, backslash and line continuation deleted, or
/// `None` when it has none. For a scan that already ignores where quotes
/// begin and end, so the body of `bash -c '\sudo id'` is read too.
pub(super) fn stripped(text: &str) -> Option<String> {
    if !text.contains(['\\', '"', '\'']) {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next_if_eq(&'\n');
            }
            '"' | '\'' => {}
            // `$'…'` and `$"…"`: the `$` belongs to the quote.
            '$' if matches!(chars.peek(), Some('"' | '\'')) => {}
            c => out.push(c),
        }
    }
    Some(out)
}

/// Every other way to read `cmd` that differs from the text as written: with
/// its words' needless quoting removed, without its prose, and both. For a
/// scan that must tell a quoted argument from a command.
pub(super) fn readings(cmd: &str) -> Vec<String> {
    let bare = without_prose(cmd);
    let plain = plain_words(cmd);
    let bare_plain = bare.as_deref().and_then(plain_words);
    [plain, bare, bare_plain].into_iter().flatten().collect()
}

/// `cmd` without its comments and heredocs (operator, body and terminator),
/// or `None` when it has none. Bash reads neither as commands, so the
/// apostrophe of a `# don't` opens no quote there; to a scan that tracks
/// quotes it would hide every command after it.
fn without_prose(cmd: &str) -> Option<String> {
    let mut out = String::with_capacity(cmd.len());
    let mut rest = cmd;
    let mut quote: Option<char> = None;
    let mut pending: Vec<(String, bool)> = Vec::new();
    while let Some(c) = rest.chars().next() {
        // A `$(…)` inside double quotes may hold a heredoc of its own.
        if quote != Some('\'') && rest.starts_with("<<") {
            if let Some(word) = rest.strip_prefix("<<<") {
                out.push_str("<<<");
                rest = word;
                continue;
            }
            let after = &rest[2..];
            let dash = after.starts_with('-');
            let word = after[usize::from(dash)..].trim_start_matches([' ', '\t']);
            if let Some((delim, _, len)) = delimiter(word) {
                pending.push((delim, dash));
                rest = &word[len..];
                continue;
            }
        }
        if quote.is_none() && c == '#' && out.chars().next_back().is_none_or(ends_word) {
            rest = &rest[rest.find('\n').unwrap_or(rest.len())..];
            continue;
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            (None | Some('"'), '\\') => {
                if let Some(next) = rest.chars().next() {
                    out.push(next);
                    rest = &rest[next.len_utf8()..];
                }
            }
            (None | Some('"'), '\n') => {
                for (delim, dash) in pending.drain(..) {
                    // No terminator: not a heredoc (`$((1<<n))`), or not one
                    // whose end is known. What follows stays.
                    if let Some((_, end)) = terminator(rest, &delim, dash) {
                        rest = &rest[end..];
                    }
                }
            }
            _ => {}
        }
    }
    (out != cmd).then_some(out)
}

/// Does `c`, outside quotes, end the word before it?
fn ends_word(c: char) -> bool {
    c.is_whitespace() || WORD_END.contains(&c)
}

/// `cmd` with each word that is plain once its quotes are removed written
/// that way (`"eval"` → `eval`), and every other word left as it is, so
/// `grep "| sh" f` keeps its quotes. `None` when nothing changes.
fn plain_words(cmd: &str) -> Option<String> {
    let mut out = String::with_capacity(cmd.len());
    let mut chars = cmd.chars().peekable();
    while let Some(&c) = chars.peek() {
        if ends_word(c) {
            out.push(c);
            chars.next();
        } else {
            out.push_str(&next_word(&mut chars));
        }
    }
    (out != cmd).then_some(out)
}

/// Consume one word: its value when that is plain text, else as written.
fn next_word(chars: &mut std::iter::Peekable<std::str::Chars>) -> String {
    let mut raw = String::new();
    let mut value = String::new();
    // False once the word holds something its value alone would misstate: an
    // escaped `$`, an ANSI-C escape, a quote that never closes.
    let mut plain = true;
    let mut quoted = false;
    let mut quote: Option<char> = None;
    while let Some(&c) = chars.peek() {
        if quote.is_none() && ends_word(c) {
            break;
        }
        chars.next();
        raw.push(c);
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('\''), c) => {
                plain &= !matches!(c, '$' | '\\');
                value.push(c);
            }
            (_, '\\') => {
                let Some(next) = chars.next() else {
                    plain = false;
                    break;
                };
                raw.push(next);
                if next != '\n' {
                    // Inside `"…"` a backslash before any other character is
                    // itself literal; `is_plain` refuses it either way.
                    if quote.is_some() && !matches!(next, '"' | '\\') {
                        value.push('\\');
                    }
                    plain &= next != '$';
                    value.push(next);
                }
            }
            (None, '"' | '\'') => {
                quote = Some(c);
                quoted = true;
            }
            (None, '$') if matches!(chars.peek(), Some('"' | '\'')) => {}
            (_, c) => value.push(c),
        }
    }
    plain &= quote.is_none();
    if value.is_empty() && !quoted {
        return value; // only line continuations
    }
    if plain && !value.is_empty() && value.chars().all(is_plain) {
        value
    } else {
        raw
    }
}

/// Characters that mean the same with and without quotes, plus the ones of a
/// `$name` / `${name}` reference, which double quotes do not stop.
fn is_plain(c: char) -> bool {
    c.is_alphanumeric()
        || matches!(
            c,
            '_' | '-' | '.' | '/' | '+' | '=' | ':' | '@' | '%' | ',' | '$' | '{' | '}'
        )
}

#[cfg(test)]
mod tests {
    use super::{plain_words, stripped, without_prose};

    #[test]
    fn stripped_joins_the_pieces_of_a_word() {
        for (text, want) in [
            (r"\sudo id", "sudo id"),
            (r#"s"u"do id"#, "sudo id"),
            ("su\\\ndo id", "sudo id"),
            (r"bash -c '\sudo id'", "bash -c sudo id"),
            (r#"bash -c "\"sudo\" id""#, "bash -c sudo id"),
            ("s$'u'do id", "sudo id"),
        ] {
            assert_eq!(stripped(text).as_deref(), Some(want), "{text:?}");
        }
        assert_eq!(stripped("sudo id"), None);
    }

    #[test]
    fn plain_words_rewrites_only_words_that_are_plain() {
        for (cmd, want) in [
            (r#""eval" $X"#, "eval $X"),
            (r"\eval $X", "eval $X"),
            ("e\\\nval $X", "eval $X"),
            ("env \\\n  bash -c \"$X\"", "env   bash -c $X"),
            (r#"echo $X | s""h"#, "echo $X | sh"),
            (r#"$"eval" x"#, "eval x"),
            ("''$X", "$X"),
        ] {
            assert_eq!(plain_words(cmd).as_deref(), Some(want), "{cmd:?}");
        }
    }

    #[test]
    fn without_prose_drops_comments_and_heredocs() {
        for (cmd, want) in [
            ("# don't\nls", "\nls"),
            ("ls # don't", "ls "),
            ("cat > f <<'E F'\ndon't\nE F\nls", "cat > f \nls"),
            ("cat <<A <<-B\nit's\nA\n\tB\nls", "cat  \nls"),
            ("echo \"$(cat <<'E'\nsay \"\nE\n)\"", "echo \"$(cat \n)\""),
        ] {
            assert_eq!(without_prose(cmd).as_deref(), Some(want), "{cmd:?}");
        }
        for cmd in [
            "echo 'a # b' \"c # d\" e#f $# ${#x} \\# g",
            "cat <<< \"don't\"",
            "echo '<<E'\nls\nE",
        ] {
            assert_eq!(without_prose(cmd), None, "{cmd:?}");
        }
    }

    /// Quotes that make their content data must survive, or the scan would
    /// read an argument as a command.
    #[test]
    fn plain_words_keeps_quotes_that_matter() {
        for cmd in [
            r#"grep "| sh" f"#,
            "echo '$X'",
            r"\$X y",
            r#""\$X" y"#,
            r"$'\x73udo' id",
            "sh -c ''",
            "echo 'never closed",
            "echo don't stop",
            "echo a\\",
        ] {
            assert_eq!(plain_words(cmd), None, "{cmd:?}");
        }
    }
}
