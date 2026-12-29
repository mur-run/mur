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
    /// name.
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
                seen.history.push(typed_line(&send));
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
        Some(self.0.get(name)?.history.join(", then "))
    }
}

/// What `send` types, as a person should read it: `rm -rf /srv/x ⏎`, with any
/// other key in brackets.
pub fn typed_line(send: &Send) -> String {
    let mut out = String::new();
    for t in keys::typed(&send.keys, send.literal) {
        match t {
            Typed::Char('\n') => {
                if !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
                out.push_str("⏎ ");
            }
            Typed::Char(c) => out.push(c),
            Typed::Key { name, .. } => out.push_str(&format!("[{name}]")),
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
