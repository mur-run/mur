//! Heredoc lifting: bodies are pulled out of the command line and replaced
//! by placeholder words so each stays attached to the segment that
//! redirected it. See the parent module docs, "Heredocs, recursively".

/// Delimits a placeholder. A control character no real command contains; a
/// command that already carries one is refused, so none can be forged.
const MARK: char = '\u{1}';

/// Placeholder left in the line where a heredoc body was lifted out.
fn heredoc_marker(i: usize) -> String {
    format!("{MARK}HEREDOC{i}{MARK}")
}

/// A heredoc body lifted out of a command line, exactly as bash passes it on.
pub(super) struct Heredoc {
    pub(super) body: String,
}

/// Lift every heredoc body out of `cmd`, leaving a placeholder word where the
/// `<<TAG` operator stood.
///
/// The placeholder matters: it keeps each body attached to the segment that
/// redirected it, so `a <<X` and `b <<Y` cannot have their bodies swapped by a
/// later pass. Returns `None` if a heredoc is opened and never terminated —
/// an unterminated body is content this parser never sees.
///
/// Also `None` if bash would expand a body (unquoted tag with a `$`, a
/// backtick or a backslash). That runs on this machine whatever the heredoc
/// is attached to, even a bare assignment, so it is refused here and not
/// where it is used.
pub(super) fn strip_heredocs(cmd: &str) -> Option<(String, Vec<Heredoc>)> {
    if has_marker(cmd) {
        return None;
    }
    let mut line = String::new();
    let mut docs: Vec<Heredoc> = Vec::new();
    let mut rest = cmd.to_string();
    loop {
        let Some(pos) = find_heredoc_op(&rest) else {
            line.push_str(&rest);
            if !docs.is_empty() && has_complex_expansion(&line) {
                return None;
            }
            return Some((line, docs));
        };
        line.push_str(&rest[..pos]);
        // Past the `<<`, and past a `-` (tab-stripping form).
        let after = &rest[pos + 2..];
        let (after, strip_tabs) = match after.strip_prefix('-') {
            Some(after) => (after, true),
            None => (after, false),
        };
        let after = after.trim_start_matches(' ');
        let (tag, tag_quoted, consumed) = read_heredoc_tag(after)?;
        let body_start = &after[consumed..];
        // The body begins on the NEXT line.
        let nl = body_start.find('\n')?;
        let (head_tail, body_and_rest) = body_start.split_at(nl + 1);
        if stays_open(head_tail) {
            return None;
        }
        let (body, remainder) = split_at_tag(body_and_rest, &tag, strip_tabs)?;
        if !tag_quoted && body.contains(['$', '`', '\\']) {
            return None;
        }
        line.push_str(&heredoc_marker(docs.len()));
        line.push_str(head_tail);
        docs.push(Heredoc { body });
        rest = remainder;
    }
}

/// Byte offset of the next `<<` that is a heredoc operator — outside quotes,
/// and not the `<<<` here-string (whose word is data, not a body).
fn find_heredoc_op(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < b.len() {
        let c = b[i];
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => {
                if c == b'\'' || c == b'"' {
                    quote = Some(c);
                } else if c == b'<' && b.get(i + 1) == Some(&b'<') {
                    if b.get(i + 2) == Some(&b'<') {
                        return None; // here-string: not a body, refuse later
                    }
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

/// Read the heredoc tag at the start of `s`. Returns the tag, whether it was
/// quoted, and how many bytes it occupied.
///
/// `None` unless the tag is non-empty plain text. Bash strips quotes and backslashes
/// from it and ends it at `<` or `>`; reading `<<l's'` as anything but `ls`
/// would misplace the end of the body, and what follows runs on this machine.
fn read_heredoc_tag(s: &str) -> Option<(String, bool, usize)> {
    let (tag, quoted, len) = split_heredoc_tag(s)?;
    let plain = |c: char| c.is_ascii_alphanumeric() || TAG_PUNCTUATION.contains(&c);
    (!tag.is_empty() && tag.chars().all(plain)).then_some((tag, quoted, len))
}

/// Allowed in a tag besides letters and digits.
const TAG_PUNCTUATION: &[char] = &['_', '-', '.'];

fn split_heredoc_tag(s: &str) -> Option<(String, bool, usize)> {
    let b = s.as_bytes();
    let first = *b.first()?;
    if first == b'\'' || first == b'"' {
        let end = s[1..].find(first as char)? + 1;
        return Some((s[1..end].to_string(), true, end + 1));
    }
    let end = s
        .find(|c: char| super::is_blank(c) || matches!(c, '\n' | ';' | '&' | '|'))
        .unwrap_or(s.len());
    if end == 0 {
        return None;
    }
    Some((s[..end].to_string(), false, end))
}

/// Does the rest of the `<<TAG` line leave a quote or a parenthesis open? The
/// command then continues, and bash starts the body after a later line.
fn stays_open(line: &str) -> bool {
    let mut quote = None;
    let mut parens = 0i32;
    for c in line.chars() {
        match (quote, c) {
            (Some(q), _) if q == c => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '(') => parens += 1,
            (None, ')') => parens -= 1,
            _ => {}
        }
    }
    quote.is_some() || parens > 0
}

/// Does `line` hold a `${…}` other than plain `${name}`, or a `$[…]`? Bash
/// reads these across lines and takes a `<<` inside one as text, so either
/// can move a body or make one that is not there.
fn has_complex_expansion(line: &str) -> bool {
    let plain_name = |after: &str| {
        after.split_once('}').is_some_and(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    };
    line.contains("$[") || line.split("${").skip(1).any(|after| !plain_name(after))
}

/// Split a heredoc body at its terminator: a line that is exactly the tag,
/// after leading tabs for `<<-`. As in bash, a space or `\r` beside the tag
/// makes it one more line of the body.
fn split_at_tag(s: &str, tag: &str, strip_tabs: bool) -> Option<(String, String)> {
    let mut offset = 0usize;
    for line in s.split_inclusive('\n') {
        let text = line.strip_suffix('\n').unwrap_or(line);
        let text = if strip_tabs {
            text.trim_start_matches('\t')
        } else {
            text
        };
        if text == tag {
            let body = s[..offset].to_string();
            let rest = s[offset + line.len()..].to_string();
            return Some((body, rest));
        }
        offset += line.len();
    }
    None
}

/// Does `word` hold a placeholder, alone or glued to other text?
pub(super) fn has_marker(word: &str) -> bool {
    word.contains(MARK)
}

/// The body behind a placeholder word, as written; `None` for any other word.
///
/// The match is exact: in `touch<<E` the placeholder is glued to `touch`,
/// which is still a command word. [`has_marker`] finds that case.
pub(super) fn heredoc_for<'a>(raw: &str, docs: &'a [Heredoc]) -> Option<&'a str> {
    let i = (0..docs.len()).find(|&i| raw == heredoc_marker(i))?;
    Some(&docs[i].body)
}
