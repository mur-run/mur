//! Which encoding a fetched document is in, and its text.

use crate::tags::{
    RAW_TEXT, attribute, comment_len, element_end, starts_markup, tag_end, tag_name,
};
use encoding_rs::{BIG5, EUC_KR, Encoding, GBK, SHIFT_JIS, UTF_8};

/// How far into a document browsers look for its declared encoding.
const DECLARATION_SCAN_BYTES: usize = 1024;

/// Windows code page names that servers send (Java's `MS950`, for one) but the
/// web's list of encoding labels leaves out.
const CODE_PAGES: [(&str, &Encoding); 4] = [
    ("932", SHIFT_JIS),
    ("936", GBK),
    ("949", EUC_KR),
    ("950", BIG5),
];

/// Decode a document that can declare its own encoding (HTML, XML). A byte
/// order mark wins, then the Content-Type, then the document. The flag says
/// whether some bytes were not valid in that encoding.
pub(crate) fn decode_markup(content_type: &str, body: &[u8]) -> (String, bool) {
    let head = String::from_utf8_lossy(&body[..body.len().min(DECLARATION_SCAN_BYTES)]);
    // A UTF-16 declaration that could be read as ASCII is wrong; browsers use
    // UTF-8 then, and so does `output_encoding`.
    let declared = || declared_in(&head).map(Encoding::output_encoding);
    decode(
        label_after(content_type, "charset=").or_else(declared),
        body,
    )
}

/// Decode a body only its Content-Type describes: `charset=` inside plain text
/// or JSON is content, not a declaration.
pub(crate) fn decode_plain(content_type: &str, body: &[u8]) -> (String, bool) {
    decode(label_after(content_type, "charset="), body)
}

fn decode(encoding: Option<&'static Encoding>, body: &[u8]) -> (String, bool) {
    let (text, _, had_errors) = encoding.unwrap_or(UTF_8).decode(body);
    (text.into_owned(), had_errors)
}

/// The encoding a document declares: in a `<meta>` tag, or else in the XML
/// declaration it starts with. The same words anywhere else (another script's
/// `charset`, a link, a comment) say nothing about the document.
fn declared_in(head: &str) -> Option<&'static Encoding> {
    let head = head.to_ascii_lowercase();
    let mut at = 0;
    while let Some(next) = head[at..].find('<') {
        at += next;
        let rest = &head[at..];
        if !starts_markup(rest) {
            at += 1;
            continue;
        }
        if rest.starts_with("<!--") {
            let Some(len) = comment_len(rest) else { break };
            at += len;
            continue;
        }
        let Some(end) = tag_end(&head, at) else { break };
        let name = tag_name(rest);
        if name == "meta"
            && let Some(encoding) = declared_in_meta(&head[at..end])
        {
            return Some(encoding);
        }
        at = end;
        if RAW_TEXT.contains(&name) {
            at = element_end(&head, end, name).1;
        }
    }
    let start = head.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if !starts_markup(start) || tag_name(start) != "?xml" {
        return None;
    }
    for_label(attribute(&start[..tag_end(start, 0)?], "encoding")?)
}

fn declared_in_meta(tag: &str) -> Option<&'static Encoding> {
    if let Some(label) = attribute(tag, "charset") {
        return for_label(label);
    }
    let is_content_type = attribute(tag, "http-equiv")?.trim() == "content-type";
    label_after(attribute(tag, "content")?, "charset=").filter(|_| is_content_type)
}

fn label_after(text: &str, key: &str) -> Option<&'static Encoding> {
    let text = text.to_ascii_lowercase();
    let label = text.split_once(key)?.1;
    let label = label.trim_start_matches(['"', '\'', ' ']);
    let end = label.find(|c: char| !c.is_ascii_alphanumeric() && !"-_:.".contains(c));
    let label = &label[..end.unwrap_or(label.len())];
    for_label(label)
}

/// The encoding with this lower-case name.
fn for_label(label: &str) -> Option<&'static Encoding> {
    let label = label.trim().trim_end_matches('/');
    Encoding::for_label(label.as_bytes()).or_else(|| {
        let page = label
            .strip_prefix("ms")
            .or_else(|| label.strip_prefix("cp"))?;
        let known = CODE_PAGES.iter().find(|(number, _)| *number == page);
        known.map(|(_, encoding)| *encoding)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The encoding used for a document that starts with `head`.
    fn used(content_type: &str, head: &str) -> &'static str {
        let body = [head.as_bytes(), b"\xa4\xa4"].concat();
        let (text, _) = decode_markup(content_type, &body);
        match &text[head.len()..] {
            "中" => "big5",
            "¤¤" => "windows-1252",
            _ => "utf-8",
        }
    }

    #[test]
    fn a_page_declares_its_encoding_in_a_meta_tag() {
        for head in [
            "<meta charset=big5>",
            "<META data-x='>' CHARSET = \"Big5\" />",
            "<meta charset=big5/>",
            "<meta http-equiv=content-type content='text/html; charset=big5'>",
            "<meta content='text/html; charset=big5' http-equiv='Content-Type'>",
            "<!-- <meta charset=utf-8> --><meta charset=big5>",
            "<script>if (a<b) '<meta charset=utf-8>'</script><meta charset=big5>",
            "<meta charset=nonsense><meta charset=big5>",
            "a < b <meta charset=ms950>",
            "\n<?xml version='1.0' encoding='big5'?><html>",
        ] {
            assert_eq!(used("text/html", head), "big5", "{head}");
        }
    }

    #[test]
    fn an_encoding_named_elsewhere_is_not_the_pages() {
        for head in [
            "<script src=a.js charset=big5></script>",
            "<link rel=stylesheet charset=big5>",
            "<!-- charset=big5 <meta charset=big5> -->",
            "<!-- <meta charset=big5>",
            "<a href='/?encoding=big5&charset=big5'>x</a>",
            "<a title='<meta charset=big5>'>x</a>",
            "<title><meta charset=big5></title>",
            "<script>'<meta charset=big5>'</script>",
            "<meta name=description content='about charset=big5'>",
            "<meta data-charset=big5>",
            "<meta = == charset>",
            "<p>encoding=big5 charset=big5</p>",
            "<p>x</p><?xml version='1.0' encoding='big5'?>",
            // Cut off, so the name may be too.
            "<meta charset=big5",
        ] {
            assert_eq!(used("text/html", head), "utf-8", "{head}");
        }
    }

    #[test]
    fn xml_declares_its_encoding_only_in_its_declaration() {
        let xml = "<?xml version=\"1.0\" encoding=\"big5\"?><x>";
        assert_eq!(used("application/rss+xml", xml), "big5");
        let quoted = "<rss><![CDATA[<meta charset=big5>]]>";
        assert_eq!(used("application/rss+xml", quoted), "utf-8");
    }

    #[test]
    fn the_content_type_wins_over_the_page() {
        let head = "<meta charset=utf-8>";
        assert_eq!(used("text/html; charset=big5", head), "big5");
        assert_eq!(used("text/html; charset=latin1", head), "windows-1252");
    }
}
