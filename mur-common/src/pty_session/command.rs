//! Finding `mur pty` calls in the text of a `bash` command.
//!
//! This reader is lenient: it splits text no strict parser would accept, and
//! looks inside quoted arguments, because its answers only ever raise a tier.
//! What an approval may cover is decided on strictly parsed words instead
//! (`hitl::pty_grant`).

/// Subcommands that never type into an open session, plus the help flag.
pub const QUIET: &[&str] = &[
    "run", "start", "capture", "wait", "list", "stop", "help", "--help",
];
pub const PTY: &str = "pty";
pub const SEND: &str = "send";
pub const START: &str = "start";

const LITERAL: &str = "--literal";
/// Ends the flags, as clap reads it.
const END_OF_FLAGS: &str = "--";
/// How deep to look for a command inside a quoted argument.
const MAX_NESTING: usize = 3;

/// The arguments of one `mur pty send`, read as clap reads them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Send {
    pub name: String,
    pub keys: Vec<String>,
    pub literal: bool,
}

impl Send {
    /// `args` is what follows the word `send`. `None` for a flag this does not
    /// know, since it could hide which word is the name, or for no input.
    pub fn parse(args: &[String]) -> Option<Self> {
        let mut literal = false;
        let mut flags_ended = false;
        let mut rest = args;
        let mut next_operand = |rest: &mut &[String]| -> Option<()> {
            while let (false, Some((w, tail))) = (flags_ended, rest.split_first()) {
                match w.as_str() {
                    LITERAL if !literal => literal = true,
                    END_OF_FLAGS => flags_ended = true,
                    _ => break,
                }
                *rest = tail;
            }
            (flags_ended || rest.first().is_some_and(|w| w != LITERAL)).then_some(())
        };
        next_operand(&mut rest)?;
        let (name, tail) = rest.split_first()?;
        if name.starts_with('-') {
            return None;
        }
        rest = tail;
        next_operand(&mut rest)?;
        (!rest.is_empty()).then(|| Self {
            name: name.clone(),
            keys: rest.to_vec(),
            literal,
        })
    }
}

/// The arguments of everything in `cmd` that may be a `mur pty send`: a
/// subcommand this does not know counts, so a new one is judged too.
pub fn possible_sends(cmd: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    collect(cmd, 0, &mut out);
    out
}

fn collect(cmd: &str, depth: usize, out: &mut Vec<Vec<String>>) {
    for words in simple_commands(cmd) {
        for (i, w) in words.iter().enumerate() {
            let is_pty = w.rsplit('/').next() == Some(PTY);
            if is_pty
                && words
                    .get(i + 1)
                    .is_some_and(|s| !QUIET.contains(&s.as_str()))
            {
                out.push(words[i + 2..].to_vec());
                break;
            }
            // `bash -c 'mur pty send …'`
            if depth < MAX_NESTING && w.contains(PTY) && w.contains(char::is_whitespace) {
                collect(w, depth + 1, out);
            }
        }
    }
}

/// `text` split into simple commands and those into words, quotes removed.
fn simple_commands(text: &str) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = vec![Vec::new()];
    let mut word: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('\''), c) => word.get_or_insert_default().push(c),
            (_, '\\') => match chars.next() {
                Some('\n') | None => {}
                Some(n) => {
                    let w = word.get_or_insert_default();
                    if quote.is_some() && !"\"\\$`".contains(n) {
                        w.push('\\');
                    }
                    w.push(n);
                }
            },
            (Some(_), c) => word.get_or_insert_default().push(c),
            (None, '\'' | '"') => {
                word.get_or_insert_default();
                quote = Some(c);
            }
            (None, '$') if matches!(chars.peek(), Some('\'' | '"')) => {}
            (None, c) if c.is_whitespace() || ";&|()`<>".contains(c) => {
                if let (Some(w), Some(last)) = (word.take(), out.last_mut()) {
                    last.push(w);
                }
                if c == '\n' || !c.is_whitespace() {
                    out.push(Vec::new());
                }
            }
            (None, c) => word.get_or_insert_default().push(c),
        }
    }
    if let (Some(w), Some(last)) = (word, out.last_mut()) {
        last.push(w);
    }
    out.retain(|c| !c.is_empty());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(ToString::to_string).collect()
    }

    fn parsed(a: &[&str]) -> Option<(String, Vec<String>, bool)> {
        Send::parse(&v(a)).map(|s| (s.name, s.keys, s.literal))
    }

    #[test]
    fn flags_are_read_only_where_clap_reads_them() {
        let ok = |keys: &[&str], literal| Some(("d".to_owned(), v(keys), literal));
        assert_eq!(parsed(&["d", "ls", "Enter"]), ok(&["ls", "Enter"], false));
        assert_eq!(parsed(&["--literal", "d", "Enter"]), ok(&["Enter"], true));
        assert_eq!(parsed(&["d", "--literal", "Enter"]), ok(&["Enter"], true));
        assert_eq!(
            parsed(&["d", "x", "--literal"]),
            ok(&["x", "--literal"], false)
        );
        assert_eq!(parsed(&["d", "--", "--literal"]), ok(&["--literal"], false));
        assert_eq!(parsed(&["d", "-rf"]), ok(&["-rf"], false));
        assert_eq!(parsed(&["--", "d", "--literal"]), ok(&["--literal"], false));
    }

    #[test]
    fn an_unknown_flag_or_missing_input_is_not_a_send() {
        for a in [&["--new", "d", "x"][..], &["d"], &[], &["d", "--literal"]] {
            assert_eq!(parsed(a), None, "{a:?}");
        }
    }

    #[test]
    fn sends_are_found_however_the_shell_spells_them() {
        for cmd in [
            "mur pty send d r m",
            "$m pty send d r m",
            "ls && mur pty send d r m; ls",
            "bash -c 'mur pty send d r m'",
            r#"bash -c "sh -c 'mur pty send d r m'""#,
            "mur p\\ty s''end d r m",
            "mur pty \\\n send d r m",
            "mur pty $X d r m",
        ] {
            assert_eq!(possible_sends(cmd), [v(&["d", "r", "m"])], "{cmd}");
        }
        for cmd in ["mur pty capture d", "git add src/cmd/pty", "mur pty --help"] {
            assert!(possible_sends(cmd).is_empty(), "{cmd}");
        }
    }
}
