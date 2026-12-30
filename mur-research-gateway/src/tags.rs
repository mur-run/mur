//! Where tags, comments and raw-text elements in markup begin and end.

/// Elements whose contents are text to the parser: no tag inside them counts.
pub(crate) const RAW_TEXT: [&str; 4] = ["script", "style", "title", "textarea"];

/// Whether `s` starts a tag, comment or declaration. Any other `<` is text.
pub(crate) fn starts_markup(s: &str) -> bool {
    let mut bytes = s.bytes();
    if bytes.next() != Some(b'<') {
        return false;
    }
    match bytes.next() {
        Some(b'!' | b'?') => true,
        Some(b'/') => bytes.next().is_some_and(|b| b.is_ascii_alphabetic()),
        Some(b) => b.is_ascii_alphabetic(),
        None => false,
    }
}

/// The name in a tag, with the leading `/` of a closing one.
pub(crate) fn tag_name(tag: &str) -> &str {
    let name = &tag[1..];
    let ends = |(i, c): (usize, char)| c.is_whitespace() || c == '>' || (c == '/' && i > 0);
    let end = name.char_indices().find(|&at| ends(at)).map(|(i, _)| i);
    &name[..end.unwrap_or(name.len())]
}

/// Just past the `>` closing the tag at `tag`, if it is closed; one in a quoted
/// value does not count. A quote opens a value only after `=`: `<p title=it's>`
/// has none.
pub(crate) fn tag_end(source: &str, tag: usize) -> Option<usize> {
    let (mut quote, mut last) = (None, b' ');
    for (i, b) in source.bytes().enumerate().skip(tag) {
        match (quote, b) {
            (None, b'>') => return Some(i + 1),
            (None, b'"' | b'\'') if last == b'=' => quote = Some(b),
            (Some(q), _) if q == b => quote = None,
            _ => {}
        }
        if !b.is_ascii_whitespace() {
            last = b;
        }
    }
    None
}

/// Length of the comment that `s` starts with, if it is closed. Browsers also
/// accept `--!>` as the end, and `<!-->` as a whole comment.
pub(crate) fn comment_len(s: &str) -> Option<usize> {
    let closes = |i: usize| {
        let before = &s[..i];
        before.ends_with("--") || (i >= "<!----!".len() && before.ends_with("--!"))
    };
    let mut ends = s.match_indices('>').map(|(i, _)| i);
    ends.find(|&i| closes(i)).map(|i| i + 1)
}

/// Where the contents of the element `name` starting at `from` end, and where
/// the document goes on after its closing tag. `lower` is in lower case.
pub(crate) fn element_end(lower: &str, from: usize, name: &str) -> (usize, usize) {
    let close = format!("</{name}");
    let ends = |b: &u8| b.is_ascii_whitespace() || matches!(b, b'/' | b'>');
    lower[from..]
        .match_indices(&close)
        .map(|(i, _)| from + i)
        .find(|i| lower.as_bytes().get(i + close.len()).is_some_and(ends))
        .map_or((lower.len(), lower.len()), |i| {
            (i, tag_end(lower, i).unwrap_or(lower.len()))
        })
}

/// The value of the attribute `name` in a whole tag, `<` and `>` included.
pub(crate) fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let skip = |c: char| c.is_whitespace() || c == '/';
    let mut rest = tag[1 + tag_name(tag).len()..].strip_suffix('>')?;
    loop {
        rest = rest.trim_start_matches(skip);
        // An attribute name may start with `=`, which keeps this moving.
        let first = rest.chars().next()?.len_utf8();
        let end = rest[first..].find(|c: char| skip(c) || c == '=');
        let (found, after) = rest.split_at(end.map_or(rest.len(), |i| first + i));
        rest = after;
        let mut value = "";
        if let Some(after) = rest.trim_start().strip_prefix('=') {
            let after = after.trim_start();
            let quote = after.chars().next().filter(|c| matches!(c, '"' | '\''));
            (value, rest) = match quote {
                Some(quote) => after[1..].split_once(quote)?,
                None => after.split_at(after.find(char::is_whitespace).unwrap_or(after.len())),
            };
        }
        if found == name {
            return Some(value);
        }
    }
}
