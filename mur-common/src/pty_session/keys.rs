//! tmux-style key names for `mur pty send`.

/// The bytes a terminal sends for `args`. An argument that is not a key name
/// is typed as is; `literal` types all of them as is. `app_cursor` is the
/// terminal's application-cursor mode, which changes the arrow keys.
pub fn encode(args: &[String], literal: bool, app_cursor: bool) -> Vec<u8> {
    args.iter()
        .flat_map(|a| {
            (!literal)
                .then(|| key(a, app_cursor))
                .flatten()
                .unwrap_or_else(|| a.as_bytes().to_vec())
        })
        .collect()
}

/// One thing a `send` types, for judging what it means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Typed {
    /// A character. `Enter`, `C-m` and `C-j` are `\n`, `Space` is a space.
    Char(char),
    /// Anything else: a named key or a raw control character.
    Key { name: String, bytes: Vec<u8> },
}

/// What [`encode`] types for the same arguments. A key is whatever its table
/// says is one, so a name added there is never mistaken for text here.
pub fn typed(args: &[String], literal: bool) -> Vec<Typed> {
    let mut out = Vec::new();
    for a in args {
        match (!literal).then(|| key(a, false)).flatten() {
            Some(bytes) => out.push(match bytes.as_slice() {
                b"\r" | b"\n" => Typed::Char('\n'),
                b" " => Typed::Char(' '),
                _ => Typed::Key {
                    name: a.clone(),
                    bytes,
                },
            }),
            None => out.extend(a.chars().map(|c| match c {
                '\r' | '\n' => Typed::Char('\n'),
                c if c.is_control() => Typed::Key {
                    name: c.escape_unicode().to_string(),
                    bytes: c.to_string().into_bytes(),
                },
                c => Typed::Char(c),
            })),
        }
    }
    out
}

/// Is `arg` typed as a key, not as text?
pub(super) fn is_key(arg: &str, literal: bool) -> bool {
    !literal && key(arg, false).is_some()
}

/// How many keys `text` seems to name, as an argument (`C-c`) or as shown
/// (`[C-c]`), and how many raw control characters other than white space it
/// has. Text that only looks like a key counts too.
pub(super) fn mentioned(text: &str) -> usize {
    let raw = text
        .chars()
        .filter(|c| c.is_control() && !c.is_whitespace())
        .count();
    let named = text
        .split(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '[' | ']'))
        // `C-[` and `C-]` lose their last character to the split.
        .filter(|w| is_key(w, false) || matches!(*w, "C-" | "M-"))
        .count();
    raw + named
}

/// Every unmodified name [`key`] knows.
#[cfg(test)]
pub(super) const NAMES: &[&str] = &[
    "Enter", "Tab", "BTab", "Escape", "Space", "BSpace", "Up", "Down", "Right", "Left", "Home",
    "End", "IC", "Insert", "DC", "Delete", "PPage", "PageUp", "PgUp", "NPage", "PageDown", "PgDn",
    "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
];

/// Each `M-` types one Escape first. They are counted in a loop because the
/// agent chooses how many there are: a call for each could overflow the stack.
fn key(name: &str, app_cursor: bool) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut rest = name;
    while let Some(after) = rest.strip_prefix("M-") {
        bytes.push(b'\x1b');
        rest = after;
    }
    let one_char = !bytes.is_empty() && rest.chars().count() == 1;
    let last =
        plain_key(rest, app_cursor).or_else(|| one_char.then(|| rest.as_bytes().to_vec()))?;
    bytes.extend(last);
    Some(bytes)
}

/// The bytes of a key name with no `M-` in front.
fn plain_key(name: &str, app_cursor: bool) -> Option<Vec<u8>> {
    if let Some(c) = name.strip_prefix("C-") {
        return control(c).map(|b| vec![b]);
    }
    let cursor = |c: char| {
        let intro = if app_cursor { "\x1bO" } else { "\x1b[" };
        format!("{intro}{c}").into_bytes()
    };
    Some(match name {
        "Enter" => b"\r".to_vec(),
        "Tab" => b"\t".to_vec(),
        "BTab" => b"\x1b[Z".to_vec(),
        "Escape" => b"\x1b".to_vec(),
        "Space" => b" ".to_vec(),
        "BSpace" => b"\x7f".to_vec(),
        "Up" => cursor('A'),
        "Down" => cursor('B'),
        "Right" => cursor('C'),
        "Left" => cursor('D'),
        "Home" => cursor('H'),
        "End" => cursor('F'),
        "IC" | "Insert" => b"\x1b[2~".to_vec(),
        "DC" | "Delete" => b"\x1b[3~".to_vec(),
        "PPage" | "PageUp" | "PgUp" => b"\x1b[5~".to_vec(),
        "NPage" | "PageDown" | "PgDn" => b"\x1b[6~".to_vec(),
        "F1" => b"\x1bOP".to_vec(),
        "F2" => b"\x1bOQ".to_vec(),
        "F3" => b"\x1bOR".to_vec(),
        "F4" => b"\x1bOS".to_vec(),
        "F5" => b"\x1b[15~".to_vec(),
        "F6" => b"\x1b[17~".to_vec(),
        "F7" => b"\x1b[18~".to_vec(),
        "F8" => b"\x1b[19~".to_vec(),
        "F9" => b"\x1b[20~".to_vec(),
        "F10" => b"\x1b[21~".to_vec(),
        "F11" => b"\x1b[23~".to_vec(),
        "F12" => b"\x1b[24~".to_vec(),
        _ => return None,
    })
}

/// The control character for the key after `C-`.
fn control(key: &str) -> Option<u8> {
    if key == "Space" {
        return Some(0);
    }
    let [b] = key.as_bytes() else {
        return None;
    };
    match b.to_ascii_uppercase() {
        b'?' => Some(0x7f),
        c @ b'@'..=b'_' => Some(c & 0x1f),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(args: &[&str], literal: bool, app: bool) -> Vec<u8> {
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        encode(&args, literal, app)
    }

    #[test]
    fn names_become_keys_and_the_rest_is_typed() {
        assert_eq!(enc(&["echo hi", "Enter"], false, false), b"echo hi\r");
        assert_eq!(enc(&["C-c", "C-[", "C-Space"], false, false), b"\x03\x1b\0");
        assert_eq!(enc(&["M-x", "M-Enter"], false, false), b"\x1bx\x1b\r");
        // Not key names after all.
        assert_eq!(
            enc(&["C-foo", "M-foo", "C-"], false, false),
            b"C-fooM-fooC-"
        );
    }

    #[test]
    fn any_number_of_meta_prefixes_is_read() {
        assert_eq!(enc(&["M-M-x"], false, false), b"\x1b\x1bx");
        assert_eq!(enc(&["M-M-"], false, false), b"M-M-");
        let many = 1_000_000;
        let typed = enc(&[&format!("{}x", "M-".repeat(many))], false, false);
        assert_eq!(typed.len(), many + 1);
    }

    #[test]
    fn literal_never_translates() {
        assert_eq!(enc(&["Enter", "C-c"], true, false), b"EnterC-c");
    }

    #[test]
    fn arrows_follow_application_cursor_mode() {
        assert_eq!(enc(&["Up"], false, false), b"\x1b[A");
        assert_eq!(enc(&["Up"], false, true), b"\x1bOA");
    }

    #[test]
    fn keys_in_a_text_are_counted() {
        for (text, n) in [
            ("ls -la\t/x\n", 0),
            ("a[C-c]rm", 1),
            ("'x' C-c Up Enter", 3),
            ("a[C-[]b", 1),
            ("a\u{3}b", 1),
        ] {
            assert_eq!(mentioned(text), n, "{text:?}");
        }
    }
}
