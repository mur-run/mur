//! Which inline scripts a page may run: the ones its HTML arrived with.
//!
//! Chrome fetches the URLs in a page's speculation rules (prefetch, prerender)
//! from the browser process, where request screening never sees them, and no
//! launch flag or protocol call turns that off. Rules are only ever an inline
//! `<script>` or a response header. The header is dropped by the caller; here
//! every inline script is allowed by hash, except one that could be rules. A
//! script that adds rules later has no hash to match either.
//!
//! The scan is not a full HTML parser and need not be: a script it misses does
//! not run, and nothing it returns can be rules, wherever the text came from.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use encoding_rs::{Encoding, UTF_8};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

/// More distinct inline scripts than any real page has. Bounds the header.
const MAX_SCRIPTS: usize = 2000;

/// How far into a document browsers look for its declared encoding.
const META_SCAN_BYTES: usize = 1024;

/// Keys of an import map, the one JSON script the page itself needs.
const IMPORT_MAP_KEYS: [&str; 3] = ["imports", "scopes", "integrity"];

/// The policy for a document with this body. Everything but inline script stays
/// as open as it was.
pub(super) fn policy(content_type: &str, body: &[u8]) -> String {
    let sources = "http: https: data: blob:";
    let mut policy = format!(
        "script-src {sources} 'unsafe-eval'; script-src-attr 'unsafe-inline'; \
         script-src-elem {sources}"
    );
    for hash in hashes(&decode(content_type, body)) {
        policy.push_str(&format!(" 'sha256-{hash}'"));
    }
    policy
}

/// Chrome hashes the script as decoded text, so a Big5 page has to be decoded
/// the same way. A wrong guess only costs scripts with non-ASCII text.
fn decode(content_type: &str, body: &[u8]) -> String {
    let head = String::from_utf8_lossy(&body[..body.len().min(META_SCAN_BYTES)]);
    let encoding = charset(content_type)
        .or_else(|| charset(&head))
        .unwrap_or(UTF_8);
    encoding.decode(body).0.into_owned()
}

fn charset(text: &str) -> Option<&'static Encoding> {
    let text = text.to_ascii_lowercase();
    let label = text.split_once("charset=")?.1;
    let label = label.trim_start_matches(['"', '\'', ' ']);
    let end = label.find(|c: char| !c.is_ascii_alphanumeric() && !"-_:.".contains(c));
    Encoding::for_label(&label.as_bytes()[..end.unwrap_or(label.len())])
}

fn hashes(html: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    // Same byte offsets as `html`: only ASCII letters change.
    let lower = html.to_ascii_lowercase();
    let mut at = 0;
    while found.len() < MAX_SCRIPTS {
        let Some(tag) = find_tag(&lower, at, "<script") else {
            break;
        };
        let Some(start) = tag_end(&lower, tag) else {
            break;
        };
        let Some(end) = find_tag(&lower, start, "</script") else {
            break;
        };
        // The HTML parser turns every line ending into `\n`.
        let text = html[start..end].replace("\r\n", "\n").replace('\r', "\n");
        if !may_be_rules(&text) {
            found.insert(STANDARD.encode(Sha256::digest(&text)));
        }
        at = end;
    }
    found
}

/// The next `name` at or after `from` that is a whole tag name.
fn find_tag(lower: &str, from: usize, name: &str) -> Option<usize> {
    let ends = |b: &u8| b.is_ascii_whitespace() || matches!(b, b'/' | b'>');
    lower[from..]
        .match_indices(name)
        .map(|(i, _)| from + i)
        .find(|i| lower.as_bytes().get(i + name.len()).is_some_and(ends))
}

/// Just past the `>` closing the tag at `tag`; one inside quotes does not count.
fn tag_end(html: &str, tag: usize) -> Option<usize> {
    let mut quote = None;
    for (i, b) in html.bytes().enumerate().skip(tag) {
        match (quote, b) {
            (None, b'>') => return Some(i + 1),
            (None, b'"' | b'\'') => quote = Some(b),
            (Some(q), _) if q == b => quote = None,
            _ => {}
        }
    }
    None
}

/// Rules are a JSON object. Refuse everything that starts like one, whatever
/// its `type` says: the same text could be added again under another type.
fn may_be_rules(text: &str) -> bool {
    let skip = |c: char| c.is_whitespace() || c.is_control() || c == '\u{feff}';
    if !text.trim_start_matches(skip).starts_with('{') {
        return false;
    }
    let json = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(text);
    !json.is_ok_and(|map| map.keys().all(|k| IMPORT_MAP_KEYS.contains(&k.as_str())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allows(html: &str, script: &str) -> bool {
        hashes(html).contains(&STANDARD.encode(Sha256::digest(script)))
    }

    #[test]
    fn a_pages_own_scripts_are_allowed() {
        assert!(allows("<script>a()</script>", "a()"));
        assert!(allows("<SCRIPT data-x='>' async>a()</Script >", "a()"));
        assert!(allows("<script>\r\na()\r</script>", "\na()\n"));
        assert!(allows("<script>1</script><p><script>2</script>", "2"));
        assert!(allows("<script>'</scripty>'</script>", "'</scripty>'"));
        let map = r#"{"imports":{"a":"/a.js"}}"#;
        assert!(allows(
            &format!("<script type=importmap>{map}</script>"),
            map
        ));
    }

    #[test]
    fn nothing_that_could_be_speculation_rules_is_allowed() {
        for rules in [
            r#"{"prefetch":[{"urls":["/x"]}]}"#,
            " \n{\"prerender\":[]}",
            "\u{feff}{\"prefetch\":[]}",
            r#"{"imports":{},"prefetch":[]}"#,
            r#"{"prefetch":[],}"#,
        ] {
            // The type does not matter: text allowed once is allowed anywhere.
            for tag in ["<script type=speculationrules>", "<script>"] {
                let html = format!("{tag}{rules}</script>");
                assert!(hashes(&html).is_empty(), "{html}");
            }
        }
    }

    #[test]
    fn broken_html_ends_the_scan() {
        for html in [
            "<script",
            "<script a='>",
            "<script>a()",
            "<scripty>a()</scripty>",
        ] {
            assert!(hashes(html).is_empty(), "{html}");
        }
    }

    #[test]
    fn the_declared_encoding_is_used() {
        let html = "<meta charset=\"big5\"><script>x='中文'</script>";
        let (body, _, _) = encoding_rs::BIG5.encode(html);
        let hash = STANDARD.encode(Sha256::digest("x='中文'"));
        assert!(policy("text/html; charset=Big5", &body).contains(&hash));
        assert!(policy("text/html", &body).contains(&hash));
        assert!(!policy("text/html; charset=utf-8", &body).contains(&hash));
    }
}
