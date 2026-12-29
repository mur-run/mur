//! The readable text of an HTML or XML document.
//!
//! A scan, not a parser: it knows only what decides whether something is text.
//! Where a construct is never closed it runs to the end, as in a browser.

/// Longest character reference looked for, `&` and `;` included.
const MAX_REFERENCE_BYTES: usize = 32;

/// HTML tags that sit inside a word or sentence. Every other tag separates the
/// text around it, or table cells and list items would run together.
const INLINE_TAGS: [&str; 26] = [
    "a", "abbr", "b", "bdi", "bdo", "cite", "code", "data", "del", "dfn", "em", "font", "i", "ins",
    "kbd", "mark", "q", "s", "small", "span", "strong", "sub", "sup", "u", "var", "wbr",
];

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Html,
    Xml,
}

#[derive(Default)]
pub(super) struct Readable {
    pub title: Option<String>,
    /// All text, title included, with whitespace collapsed.
    pub text: String,
    /// Letters and digits outside any title.
    pub body_chars: usize,
    /// The part of `body_chars` that is also outside `<noscript>`.
    pub shown_chars: usize,
    pub has_script: bool,
}

pub(super) fn read(source: &str, kind: Kind) -> Readable {
    // ASCII lowercasing keeps byte offsets valid in the original.
    let lower = source.to_ascii_lowercase();
    let mut page = Readable::default();
    let mut text = String::with_capacity(source.len() / 2);
    let mut in_noscript = false;
    let mut at = 0;
    while at < source.len() {
        let rest = &lower[at..];
        if !starts_markup(rest) {
            // Text up to the next `<`; the one here, if any, is literal.
            let next = rest.char_indices().skip(1).find(|&(_, c)| c == '<');
            let end = next.map_or(source.len(), |(i, _)| at + i);
            page.add(&decode_references(&source[at..end]), in_noscript, &mut text);
            at = end;
            continue;
        }
        if rest.starts_with("<!--") {
            // `<!-->` is a whole comment, so the end may overlap the start.
            at = rest[2..]
                .find("-->")
                .map_or(source.len(), |i| at + 2 + i + 3);
            continue;
        }
        if kind == Kind::Xml && rest.starts_with("<![cdata[") {
            let start = at + "<![cdata[".len();
            let end = lower[start..].find("]]>").map(|i| start + i);
            page.add(
                &source[start..end.unwrap_or(source.len())],
                false,
                &mut text,
            );
            at = end.map_or(source.len(), |e| e + 3);
            continue;
        }
        let start = tag_end(source, at);
        let name = tag_name(rest);
        at = start;
        if kind == Kind::Xml {
            text.push(' ');
            continue;
        }
        if !INLINE_TAGS.contains(&name.trim_start_matches('/')) {
            text.push(' ');
        }
        match name {
            "noscript" => in_noscript = true,
            "/noscript" => in_noscript = false,
            "script" | "style" | "title" | "textarea" => {
                let (end, next) = element_end(source, &lower, start, name);
                page.has_script |= name == "script";
                match name {
                    "title" => {
                        let title = collapse(&decode_references(&source[start..end]));
                        text.push_str(&title);
                        text.push(' ');
                        page.title.get_or_insert(title);
                    }
                    "textarea" => {
                        page.add(
                            &decode_references(&source[start..end]),
                            in_noscript,
                            &mut text,
                        );
                    }
                    _ => {}
                }
                at = next;
            }
            _ => {}
        }
    }
    page.text = collapse(&text);
    page
}

impl Readable {
    fn add(&mut self, piece: &str, in_noscript: bool, text: &mut String) {
        let chars = piece.chars().filter(|c| c.is_alphanumeric()).count();
        self.body_chars += chars;
        if !in_noscript {
            self.shown_chars += chars;
        }
        text.push_str(piece);
    }
}

/// Whether `s` starts a tag, comment or declaration. Any other `<` is text.
fn starts_markup(s: &str) -> bool {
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
fn tag_name(tag: &str) -> &str {
    let name = &tag[1..];
    let ends = |(i, c): (usize, char)| c.is_whitespace() || c == '>' || (c == '/' && i > 0);
    let end = name.char_indices().find(|&at| ends(at)).map(|(i, _)| i);
    &name[..end.unwrap_or(name.len())]
}

/// Just past the `>` closing the tag at `tag`; one in a quoted value does not
/// count. A quote opens a value only after `=`: `<p title=it's>` has none.
fn tag_end(source: &str, tag: usize) -> usize {
    let (mut quote, mut last) = (None, b' ');
    for (i, b) in source.bytes().enumerate().skip(tag) {
        match (quote, b) {
            (None, b'>') => return i + 1,
            (None, b'"' | b'\'') if last == b'=' => quote = Some(b),
            (Some(q), _) if q == b => quote = None,
            _ => {}
        }
        if !b.is_ascii_whitespace() {
            last = b;
        }
    }
    source.len()
}

/// Where the contents of the element `name` starting at `from` end, and where
/// the document goes on after its closing tag.
fn element_end(source: &str, lower: &str, from: usize, name: &str) -> (usize, usize) {
    let close = format!("</{name}");
    let ends = |b: &u8| b.is_ascii_whitespace() || matches!(b, b'/' | b'>');
    lower[from..]
        .match_indices(&close)
        .map(|(i, _)| from + i)
        .find(|i| lower.as_bytes().get(i + close.len()).is_some_and(ends))
        .map_or((source.len(), source.len()), |i| (i, tag_end(source, i)))
}

/// Replace character references (`&lt;`, `&#38;`) once, left to right. An `&`
/// that starts none is kept.
fn decode_references(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = rest
            .bytes()
            .take(MAX_REFERENCE_BYTES)
            .position(|b| b == b';');
        let decoded = end.and_then(|end| {
            let decoded = htmlescape::decode_html(&rest[..=end]).ok()?;
            Some((decoded, end + 1))
        });
        let (piece, used) = decoded.unwrap_or_else(|| ("&".into(), 1));
        out.push_str(&piece);
        rest = &rest[used..];
    }
    out.push_str(rest);
    out
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
