//! What a person is told about a terminal: what was typed, and what the
//! terminal was opened with.

use super::command::Send;
use super::keys::{self, Typed};
use super::name::SessionName;
use crate::hitl::pty_grant::{only_send, only_start};
use std::collections::HashMap;

/// How `mur pty start` and a `send` that moved the name report the new name.
const STARTED: &str = "started ";
const IS_NOW: &str = " is now ";

/// The terminals one observer saw being opened, by their current name.
#[derive(Debug, Clone, Default)]
pub struct Terminals(HashMap<String, Seen>);

#[derive(Debug, Clone)]
struct Seen {
    first_name: String,
    /// The command it was started with, then each input that gave it a new
    /// name. Unmasked and as typed: shown only through [`show_typed`].
    history: Vec<String>,
}

impl Terminals {
    /// Learn from a finished `bash` call. Only a call that is exactly one
    /// `start` or one `send` is read: anything else could print the same words.
    pub fn note(&mut self, cmd: &str, output: &str) {
        if let Some((stem, program)) = only_start(cmd) {
            let full = output
                .lines()
                .find_map(|l| l.strip_prefix(STARTED))
                .map(str::trim)
                .filter(|n| SessionName::parse(n).is_some_and(|n| n.stem() == stem));
            if let Some(full) = full {
                // Never replaced: a name is given out once.
                self.0.entry(full.to_owned()).or_insert_with(|| Seen {
                    first_name: full.to_owned(),
                    history: vec![shell_words::join(&program)],
                });
            }
        } else if let Some(send) = only_send(cmd) {
            let new = output
                .lines()
                .find_map(|l| l.strip_prefix(send.name.as_str())?.strip_prefix(IS_NOW))
                .and_then(|rest| rest.split_whitespace().next())
                .filter(|n| SessionName::parse(n).is_some());
            if let Some(new) = new
                && let Some(mut seen) = self.0.remove(&send.name)
            {
                seen.history.push(typed_text(&send));
                self.0.insert(new.to_owned(), seen);
            }
        }
    }

    /// The command line `name` was started with.
    pub fn started_with(&self, name: &str) -> Option<&str> {
        self.0.get(name)?.history.first().map(String::as_str)
    }

    /// The name this terminal was started under. It stays the same when the
    /// terminal gets a new one, and no other terminal has it.
    pub fn first_name(&self, name: &str) -> Option<&str> {
        Some(&self.0.get(name)?.first_name)
    }

    /// The same, followed by each input that gave the terminal a new name.
    pub fn opened_with(&self, name: &str) -> Option<String> {
        self.opened_with_by(name, &mut show_typed)
    }

    /// The same, with `show` in place of [`show_typed`] for each part.
    pub(super) fn opened_with_by(
        &self,
        name: &str,
        show: &mut dyn FnMut(&str) -> String,
    ) -> Option<String> {
        let parts: Vec<_> = self.0.get(name)?.history.iter().map(|h| show(h)).collect();
        Some(parts.join(", then "))
    }
}

/// What `send` types, as a person should read it: `rm -rf /srv/x ⏎`, with any
/// other key in brackets.
pub fn typed_line(send: &Send) -> String {
    show_typed(&typed_text(send))
}

/// What `send` types, with its text exactly as written, so that a secret in it
/// can still be recognised. Keys are named in brackets, but Enter is a newline
/// and Tab is a tab.
/// For masking only: [`show_typed`] makes it safe to show.
pub(super) fn typed_text(send: &Send) -> String {
    let mut out = String::new();
    for arg in &send.keys {
        if !keys::is_key(arg, send.literal) {
            out.push_str(arg);
            continue;
        }
        for t in keys::typed(std::slice::from_ref(arg), send.literal) {
            match t {
                Typed::Char(c) => out.push(c),
                Typed::Key { bytes, .. } if bytes == b"\t" => out.push('\t'),
                Typed::Key { name, .. } => out.push_str(&format!("[{name}]")),
            }
        }
    }
    out
}

/// `text` with each newline written as `⏎`.
pub(super) fn show_enters(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if !matches!(c, '\r' | '\n') {
            out.push(c);
            continue;
        }
        if !out.is_empty() && !out.ends_with(' ') {
            out.push(' ');
        }
        out.push_str("⏎ ");
    }
    out
}

/// [`typed_text`] as a person should read it.
pub(super) fn show_typed(text: &str) -> String {
    let mut out = String::new();
    for c in show_enters(text).chars() {
        match c {
            '\t' => out.push_str("[Tab]"),
            c if c.is_control() => out.push_str(&format!("[{}]", c.escape_unicode())),
            c => out.push(c),
        }
    }
    visible(out.trim_end())
}

/// [`visible`] for text drawn over several lines: keeps newlines and tabs.
pub fn visible_block(text: &str) -> String {
    text.split_inclusive(['\n', '\t'])
        .map(|part| {
            let body = part.trim_end_matches(['\n', '\t']);
            format!("{}{}", visible(body), &part[body.len()..])
        })
        .collect()
}

/// `text` with every character that could hide or reorder it written out.
pub fn visible(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || is_invisible(c) {
                c.escape_unicode().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// Zero-width and bidirectional formatting characters.
fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(cmd: &str) -> String {
        typed_line(&only_send(cmd).unwrap())
    }

    #[test]
    fn the_typed_line_reads_as_what_reaches_the_terminal() {
        for (args, want) in [
            ("r m Space -rf Space /srv/x Enter", "rm -rf /srv/x ⏎"),
            ("C-c", "[C-c]"),
            ("Up Enter", "[Up] ⏎"),
            ("ls Enter pwd Enter", "ls ⏎ pwd ⏎"),
            ("--literal Enter", "Enter"),
            ("a Tab 'b\tc'", "a[Tab]b[Tab]c"),
            ("'a\u{202e}b\u{200b}' Enter", "a\\u{202e}b\\u{200b} ⏎"),
        ] {
            assert_eq!(line(&format!("mur pty send d-9f31c2ab {args}")), want);
        }
        assert_eq!(visible("a\u{1b}[0m"), "a\\u{1b}[0m");
    }

    #[test]
    fn a_terminal_is_followed_through_a_new_name() {
        let mut t = Terminals::default();
        t.note(
            "mur pty start prod -- ssh u@h 'ls -la'",
            "started prod-9f31c2ab\n",
        );
        assert_eq!(t.opened_with("prod-9f31c2ab").unwrap(), "ssh u@h 'ls -la'");
        t.note("mur pty send prod-9f31c2ab ls Enter", "");
        t.note(
            "mur pty send prod-9f31c2ab 'sudo -i' Enter",
            "prod-9f31c2ab is now prod-x4be07d15 (why)\n",
        );
        assert_eq!(t.opened_with("prod-9f31c2ab"), None);
        assert_eq!(
            t.opened_with("prod-x4be07d15").unwrap(),
            "ssh u@h 'ls -la', then sudo -i ⏎"
        );
        assert_eq!(
            t.started_with("prod-x4be07d15").unwrap(),
            "ssh u@h 'ls -la'"
        );
    }

    #[test]
    fn other_output_that_looks_like_a_report_teaches_nothing() {
        let mut t = Terminals::default();
        t.note("cat log", "started prod-9f31c2ab\n");
        t.note("mur pty start prod -- ssh h", "started other-9f31c2ab\n");
        t.note(
            "mur pty start prod -- ssh h; cat log",
            "started prod-9f31c2ab\n",
        );
        assert_eq!(t.opened_with("prod-9f31c2ab"), None);
        assert_eq!(t.opened_with("other-9f31c2ab"), None);
    }
}
