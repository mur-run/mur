//! Which encoding a fetched document is in, and its text.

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
    let declared = || {
        label_after(&head, "charset=")
            .or_else(|| label_after(&head, "encoding="))
            .map(Encoding::output_encoding)
    };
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

fn label_after(text: &str, key: &str) -> Option<&'static Encoding> {
    let text = text.to_ascii_lowercase();
    let label = text.split_once(key)?.1;
    let label = label.trim_start_matches(['"', '\'', ' ']);
    let end = label.find(|c: char| !c.is_ascii_alphanumeric() && !"-_:.".contains(c));
    let label = &label[..end.unwrap_or(label.len())];
    Encoding::for_label(label.as_bytes()).or_else(|| {
        let page = label
            .strip_prefix("ms")
            .or_else(|| label.strip_prefix("cp"))?;
        let known = CODE_PAGES.iter().find(|(number, _)| *number == page);
        known.map(|(_, encoding)| *encoding)
    })
}
