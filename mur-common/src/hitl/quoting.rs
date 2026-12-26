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

mod prose;

use prose::{Heredocs, without_prose};

/// Characters that end a word outside quotes.
const WORD_END: &[char] = &[';', '&', '|', '(', ')', '<', '>'];

/// `text` with every quote, backslash and line continuation deleted, or
/// `None` when it has none. For a scan that already ignores where quotes
/// begin and end, so the body of `bash -c '\sudo id'` is read too.
pub(crate) fn stripped(text: &str) -> Option<String> {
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
    let mut texts = vec![cmd.to_string()];
    for bare in [Heredocs::Any, Heredocs::Proven].map(|h| without_prose(cmd, h)) {
        texts.extend(bare.filter(|b| !texts.contains(b)));
    }
    let plain: Vec<String> = texts.iter().filter_map(|t| plain_words(t)).collect();
    texts.drain(1..).chain(plain).collect()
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
    use super::{plain_words, stripped};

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
