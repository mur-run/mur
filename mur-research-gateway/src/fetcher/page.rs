//! Tier-1 page fetch: a plain GET, no browser.
//!
//! A worker cites whatever comes back as a success, so anything that is not the
//! page's text (an error page, an image, an empty shell) is returned as a failure
//! that says what it was.

use super::markup::{self, Kind, Readable};
use super::pdf;
use super::{
    FetchError, FetchResult, MAX_BODY_BYTES, build_client, screen_url_blocking, would_exceed,
};
use crate::charset::{decode_markup, decode_plain};
use crate::net_guard::GuardReject;
use crate::thin::MIN_CONTENT_CHARS;
use reqwest::header::{CONTENT_TYPE, LOCATION};
use std::time::Duration;

/// Most redirects followed for one fetch.
const MAX_REDIRECTS: usize = 10;

/// Longest excerpt of a refused page quoted in the failure.
const MAX_EXCERPT_CHARS: usize = 400;

/// A page with a script that mentions JavaScript and has fewer letters and
/// digits than this is a request to turn it on. x.com's has about 270.
const MIN_SCRIPT_NOTICE_CHARS: usize = 500;

/// Text with more than one unreadable character in this many was decoded with
/// the wrong encoding. A stray bad byte, or accents in an undeclared Western
/// page, stay well below it.
const GARBLED_ONE_IN: usize = 20;

pub async fn fetch_tier1(
    url: &str,
    deny: &[String],
    timeout: Duration,
) -> Result<FetchResult, FetchError> {
    let fetch = fetch_screened(url, timeout, async |u: &str| {
        screen_url_blocking(u, deny).await
    });
    // The client's timeout is per request; this one covers the redirects too.
    tokio::time::timeout(timeout, fetch)
        .await
        .unwrap_or_else(|_| Err(FetchError::Http(format!("timed out after {timeout:?}"))))
}

/// [`fetch_tier1`] with the URL screen passed in, so tests can serve pages from
/// loopback, which the real screen refuses.
///
/// ADVISORY SSRF enforcement (egress-governance spec): the screen checks the IPs
/// resolved AT SCREEN TIME, but reqwest re-resolves the host at connect time, so
/// a DNS-rebinding window between screen and connect remains open. This is
/// acceptable per the spec's advisory tier; airtight pin-to-proxy is Phase 3.
/// TODO(Phase 3): pin the connection to the screened IP via a custom
/// reqwest::dns::Resolve to close the DNS-rebinding window.
async fn fetch_screened(
    url: &str,
    timeout: Duration,
    screen: impl AsyncFn(&str) -> Result<url::Url, GuardReject>,
) -> Result<FetchResult, FetchError> {
    let client = build_client(timeout)?;
    let mut current = screen(url).await.map_err(FetchError::Guard)?;
    let mut redirects = 0;
    let resp = loop {
        let resp = client
            .get(current.clone())
            .send()
            .await
            .map_err(|e| FetchError::Http(e.to_string()))?;
        let Some(next) = redirect_target(&current, &resp)? else {
            break resp;
        };
        if redirects == MAX_REDIRECTS {
            return Err(FetchError::Http(format!(
                "gave up after {MAX_REDIRECTS} redirects"
            )));
        }
        redirects += 1;
        // Every hop gets the same screen as the first URL.
        current = screen(next.as_str()).await.map_err(FetchError::Guard)?;
    };

    let status = resp.status();
    let label = content_type(&resp);
    let media = media_type(&label);
    if !status.is_success() {
        // The status is the finding; an unreadable body must not hide it.
        let body = read_body(resp, &media).await.unwrap_or_default();
        return Err(FetchError::Http(error_page(status, &label, &body)));
    }
    let body = read_body(resp, &media).await?;
    if pdf::is_pdf(&media, &body) {
        return Ok(FetchResult {
            url: current.to_string(),
            status: status.as_u16(),
            title: None,
            text: pdf::read(&body, timeout).await?,
            tier: 1,
        });
    }
    if let Some(reason) = not_text(&media, &body) {
        return Err(FetchError::Http(reason));
    }
    let (page, had_errors) = read_page(&label, &body);
    if had_errors && is_garbled(&page.text) {
        return Err(FetchError::Http(
            "the page's text encoding is not declared correctly, so its text came out \
             garbled; retry with render: true"
                .into(),
        ));
    }
    if let Some(reason) = no_content(&page, markup_kind(&media, &body)) {
        return Err(FetchError::Http(reason));
    }
    Ok(FetchResult {
        url: current.to_string(),
        status: status.as_u16(),
        title: page.title,
        text: page.text,
        tier: 1,
    })
}

/// Where `resp` redirects to, or `None` when it is not a redirect.
fn redirect_target(
    current: &url::Url,
    resp: &reqwest::Response,
) -> Result<Option<url::Url>, FetchError> {
    let status = resp.status().as_u16();
    if !matches!(status, 301 | 302 | 303 | 307 | 308) {
        return Ok(None);
    }
    resp.headers()
        .get(LOCATION)
        .and_then(|v| std::str::from_utf8(v.as_bytes()).ok())
        .and_then(|to| current.join(to).ok())
        .map(Some)
        .ok_or_else(|| {
            FetchError::Http(format!("HTTP {status} redirect without a usable Location"))
        })
}

/// Read the body, enforcing the cap as it streams: a lying or absent
/// Content-Length must never let us buffer an unbounded body. A PDF may be
/// larger than a page, and may only show itself by how it starts.
async fn read_body(mut resp: reqwest::Response, media: &str) -> Result<Vec<u8>, FetchError> {
    if let Some(len) = resp.content_length()
        && len > pdf::MAX_PDF_BYTES as u64
    {
        return Err(FetchError::TooLarge);
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| FetchError::Http(e.to_string()))?
    {
        if would_exceed(buf.len(), chunk.len(), pdf::MAX_PDF_BYTES) {
            return Err(FetchError::TooLarge);
        }
        buf.extend_from_slice(&chunk);
        if buf.len() > MAX_BODY_BYTES && !pdf::is_pdf(media, &buf) {
            return Err(FetchError::TooLarge);
        }
    }
    Ok(buf)
}

/// The Content-Type as sent; empty when absent.
fn content_type(resp: &reqwest::Response) -> String {
    let value = resp.headers().get(CONTENT_TYPE);
    value.and_then(|v| v.to_str().ok()).unwrap_or("").into()
}

/// The Content-Type without its parameters, lowercased.
fn media_type(content_type: &str) -> String {
    let media = content_type.split(';').next().unwrap_or("");
    media.trim().to_ascii_lowercase()
}

/// Why this body cannot be read as text, or `None` when it can.
fn not_text(content_type: &str, body: &[u8]) -> Option<String> {
    if pdf::is_pdf(content_type, body) {
        return Some("this is a PDF".into());
    }
    let declared_text = content_type.starts_with("text/")
        || ["json", "xml", "javascript", "yaml"]
            .iter()
            .any(|kind| content_type.ends_with(kind));
    if declared_text {
        return None;
    }
    // No useful label: text does not contain NUL bytes, binary formats do.
    let unlabelled = matches!(content_type, "" | "application/octet-stream");
    if unlabelled && !body.contains(&0) {
        return None;
    }
    let kind = if unlabelled {
        "binary data"
    } else {
        content_type
    };
    Some(format!("this is {kind}, not text, so fetch cannot read it"))
}

/// How to read a body as markup, or `None` when it is text as it stands, where
/// a `<` is just a character. An unlabelled body is HTML if it looks like it.
fn markup_kind(media: &str, body: &[u8]) -> Option<Kind> {
    let looks_like_markup = || {
        let body = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body);
        body.trim_ascii_start().starts_with(b"<")
    };
    if media == "application/xhtml+xml" {
        Some(Kind::Xhtml)
    } else if media.contains("html") || (media.is_empty() && looks_like_markup()) {
        Some(Kind::Html)
    } else if media.ends_with("xml") {
        Some(Kind::Xml)
    } else {
        None
    }
}

/// The readable text of a body, and whether some of its bytes did not decode.
fn read_page(content_type: &str, body: &[u8]) -> (Readable, bool) {
    if let Some(kind) = markup_kind(&media_type(content_type), body) {
        let (source, had_errors) = decode_markup(content_type, body);
        return (markup::read(&source, kind), had_errors);
    }
    let (text, had_errors) = decode_plain(content_type, body);
    let page = Readable {
        text: text.trim().to_string(),
        ..Readable::default()
    };
    (page, had_errors)
}

fn is_garbled(text: &str) -> bool {
    let bad = text.matches(char::REPLACEMENT_CHARACTER).count();
    bad * GARBLED_ONE_IN > text.chars().count()
}

/// Why this page is not content, or `None` when it is. A title alone, or a
/// request to turn JavaScript on, is a shell whose script never ran.
fn no_content(page: &Readable, kind: Option<Kind>) -> Option<String> {
    let empty = "the page has no text without a browser; retry with render: true";
    if matches!(kind, None | Some(Kind::Xml)) {
        return page.text.is_empty().then(|| empty.into());
    }
    if page.body_chars == 0 {
        return Some(empty.into());
    }
    let asks_for_script = page.has_script
        && page.body_chars < MIN_SCRIPT_NOTICE_CHARS
        && page.text.to_ascii_lowercase().contains("javascript");
    let only_noscript = page.shown_chars == 0 && page.body_chars < MIN_CONTENT_CHARS;
    let shell = asks_for_script || only_noscript;
    shell.then(|| {
        format!(
            "the page needs a browser; retry with render: true. All it said was: \"{}\"",
            excerpt(&page.text)
        )
    })
}

fn excerpt(text: &str) -> String {
    text.chars().take(MAX_EXCERPT_CHARS).collect()
}

/// An HTTP error status, with what the page said when it said something.
fn error_page(status: reqwest::StatusCode, content_type: &str, body: &[u8]) -> String {
    let text = match not_text(&media_type(content_type), body) {
        Some(_) => String::new(),
        None => read_page(content_type, body).0.text,
    };
    if text.is_empty() {
        return format!("HTTP {status}");
    }
    format!("HTTP {status}. The page said: \"{}\"", excerpt(&text))
}

#[cfg(test)]
#[path = "page_tests.rs"]
mod tests;
