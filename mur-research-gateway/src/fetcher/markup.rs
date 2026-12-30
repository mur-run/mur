//! The readable text of an HTML or XML document.
//!
//! A scan, not a parser: it knows only what decides whether something is text.
//! Where a construct is never closed it runs to the end, as in a browser.

use crate::tags::{RAW_TEXT, comment_len, element_end, starts_markup, tag_end, tag_name};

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
    /// HTML in XML syntax, where `<script/>` is a whole element.
    Xhtml,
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
            at = comment_len(rest).map_or(source.len(), |len| at + len);
            continue;
        }
        if kind != Kind::Html && rest.starts_with("<![cdata[") {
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
        let start = tag_end(source, at).unwrap_or(source.len());
        let name = tag_name(rest);
        let whole_element = kind == Kind::Xhtml && source[at..start].ends_with("/>");
        at = start;
        if kind == Kind::Xml {
            text.push(' ');
            continue;
        }
        if !INLINE_TAGS.contains(&name.trim_start_matches('/')) {
            text.push(' ');
        }
        if whole_element {
            continue;
        }
        match name {
            "noscript" => in_noscript = true,
            "/noscript" => in_noscript = false,
            _ if RAW_TEXT.contains(&name) => {
                let (end, next) = element_end(&lower, start, name);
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
            let decoded = match &rest[..=end] {
                // In HTML since version 5; `htmlescape` knows version 4.
                "&apos;" => "'".into(),
                reference => htmlescape::decode_html(reference).ok()?,
            };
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
