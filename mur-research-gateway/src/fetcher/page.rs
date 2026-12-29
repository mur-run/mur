//! Tier-1 page fetch: a plain GET, no browser.
//!
//! A worker cites whatever comes back as a success, so anything that is not the
//! page's text (an error page, a PDF, an empty shell) is returned as a failure
//! that says what it was.

use super::{
    FetchError, FetchResult, MAX_BODY_BYTES, build_client, extract_title, html_to_text,
    screen_url_blocking, would_exceed,
};
use crate::net_guard::GuardReject;
use reqwest::header::{CONTENT_TYPE, LOCATION};
use std::time::Duration;

/// Most redirects followed for one fetch.
const MAX_REDIRECTS: usize = 10;

/// Longest excerpt of an error page quoted in the failure.
const MAX_EXCERPT_CHARS: usize = 400;

/// How a PDF starts, whatever the server labels it.
const PDF_MAGIC: &[u8] = b"%PDF-";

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
    let content_type = media_type(&resp);
    if !status.is_success() {
        // The status is the finding; an unreadable body must not hide it.
        let body = read_body(resp).await.unwrap_or_default();
        return Err(FetchError::Http(error_page(status, &content_type, &body)));
    }
    let body = read_body(resp).await?;
    if let Some(reason) = not_text(&content_type, &body) {
        return Err(FetchError::Http(reason));
    }
    let body = String::from_utf8_lossy(&body);
    let text = page_text(&content_type, &body);
    // A title alone is a shell whose script never ran, or a bot check.
    let has_content = !text.is_empty()
        && (!is_html(&content_type)
            || !page_text(&content_type, &without_element(&body, "title")).is_empty());
    if !has_content {
        return Err(FetchError::Http(
            "the page has no text without a browser; retry with render: true".into(),
        ));
    }
    Ok(FetchResult {
        url: current.to_string(),
        status: status.as_u16(),
        title: extract_title(&body),
        text,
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
/// Content-Length must never let us buffer an unbounded body.
async fn read_body(mut resp: reqwest::Response) -> Result<Vec<u8>, FetchError> {
    if let Some(len) = resp.content_length()
        && len > MAX_BODY_BYTES as u64
    {
        return Err(FetchError::TooLarge);
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| FetchError::Http(e.to_string()))?
    {
        if would_exceed(buf.len(), chunk.len(), MAX_BODY_BYTES) {
            return Err(FetchError::TooLarge);
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// The Content-Type without its parameters, lowercased; empty when absent.
fn media_type(resp: &reqwest::Response) -> String {
    resp.headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Why this body cannot be read as text, or `None` when it can.
fn not_text(content_type: &str, body: &[u8]) -> Option<String> {
    if content_type == "application/pdf" || body.starts_with(PDF_MAGIC) {
        return Some(
            "this is a PDF, which fetch cannot read; look for an HTML version of it".into(),
        );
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

/// An unlabelled body is read as HTML, as it always was.
fn is_html(content_type: &str) -> bool {
    content_type.is_empty() || content_type.contains("html")
}

/// The readable text of a body: in HTML, script and style contents are code.
fn page_text(content_type: &str, body: &str) -> String {
    if is_html(content_type) {
        let body = without_element(body, "script");
        html_to_text(&without_element(&body, "style"))
    } else {
        html_to_text(body)
    }
}

/// `html` with every `<name>` element and its contents replaced by a space. An
/// element that is never closed runs to the end, as it does in a browser.
fn without_element(html: &str, name: &str) -> String {
    // ASCII lowercasing keeps byte offsets valid in the original.
    let lower = html.to_ascii_lowercase();
    let (open, close) = (format!("<{name}"), format!("</{name}"));
    let mut out = String::with_capacity(html.len());
    let (mut kept, mut from) = (0, 0);
    while let Some(start) = lower[from..].find(&open).map(|i| from + i) {
        let after = start + open.len();
        // `<script` also starts `<scripture>`.
        if lower[after..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-') {
            from = after;
            continue;
        }
        out.push_str(&html[kept..start]);
        out.push(' ');
        kept = lower[after..]
            .find(&close)
            .map(|i| after + i)
            .and_then(|at| lower[at..].find('>').map(|i| at + i + 1))
            .unwrap_or(html.len());
        from = kept;
    }
    out.push_str(&html[kept..]);
    out
}

/// An HTTP error status, with what the page said when it said something.
fn error_page(status: reqwest::StatusCode, content_type: &str, body: &[u8]) -> String {
    let text = match not_text(content_type, body) {
        Some(_) => String::new(),
        None => page_text(content_type, &String::from_utf8_lossy(body)),
    };
    if text.is_empty() {
        return format!("HTTP {status}");
    }
    let excerpt: String = text.chars().take(MAX_EXCERPT_CHARS).collect();
    format!("HTTP {status}. The page said: \"{excerpt}\"")
}

#[cfg(test)]
#[path = "page_tests.rs"]
mod tests;
