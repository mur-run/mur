//! The text of a PDF.
//!
//! A PDF comes from whoever runs the site, and parsing one is where a hostile
//! file does its damage. So the gateway starts a copy of itself to do it: that
//! process has no environment, a memory ceiling and a deadline, and if it
//! crashes the fetch fails and the gateway carries on.

use super::FetchError;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// First argument that makes this binary the PDF reader instead of the gateway.
pub const READ_PDF_FLAG: &str = "--read-pdf";

/// How a PDF starts, whatever the server labels it.
const PDF_MAGIC: &[u8] = b"%PDF-";

/// How a complete PDF ends, and how far from the end readers look for it.
/// An earlier one proves nothing: files saved for the web have one near the top.
const PDF_END: &[u8] = b"%%EOF";
const PDF_END_WINDOW: usize = 1024;

/// Largest PDF downloaded. Papers with figures often pass the 5 MB page cap.
pub(super) const MAX_PDF_BYTES: usize = 20 * 1024 * 1024;

/// Most pages read from one PDF.
const MAX_PAGES: usize = 1_000;

/// Most text kept from one PDF, in bytes. Below the page cache's default
/// character budget, so a long PDF is parsed once and not once per page.
const MAX_TEXT_BYTES: usize = 3_000_000;

/// Most output accepted from the reader: the text, with room for JSON escapes.
const MAX_ANSWER_BYTES: u64 = MAX_TEXT_BYTES as u64 * 6 + 4096;

/// Memory the reader may hold. Long real papers need under 50 MB.
const MAX_MEMORY_BYTES: usize = 512 * 1024 * 1024;

/// The caller's timeout normally ends the reader. A reader whose gateway was
/// killed ends itself after this many seconds, passed in this variable.
const DEADLINE_ENV: &str = "MUR_PDF_READER_DEADLINE_SECS";

/// How much later than the caller's timeout that is, so the caller is always
/// first and can say that it was a timeout.
const DEADLINE_MARGIN_SECS: u64 = 30;

/// The deadline of a reader that was not given one.
const DEFAULT_DEADLINE_SECS: u64 = 120;

/// Nested objects recurse; the default stack is only 1 MB on Windows.
const STACK_BYTES: usize = 32 * 1024 * 1024;

/// Longest parser message passed on.
const MAX_REASON_CHARS: usize = 200;

/// The reader's answer: the last line it prints, as JSON.
#[derive(Debug, Serialize, Deserialize)]
enum Answer {
    Text(String),
    Refused(String),
}

pub(super) fn is_pdf(media_type: &str, body: &[u8]) -> bool {
    media_type == "application/pdf" || body.starts_with(PDF_MAGIC)
}

/// Whether the end of the file is missing, as after an interrupted download.
fn is_cut_short(body: &[u8]) -> bool {
    let body = body.trim_ascii_end();
    let tail = &body[body.len().saturating_sub(PDF_END_WINDOW)..];
    !tail.windows(PDF_END.len()).any(|w| w == PDF_END)
}

/// The text of `body`, read in a separate process that is killed if this
/// future is dropped, as the caller does after `timeout`.
pub(super) async fn read(body: &[u8], timeout: Duration) -> Result<String, FetchError> {
    let fail = |m: String| FetchError::Http(format!("could not read this PDF: {m}"));
    let mut child = reader()
        .map_err(|e| fail(e.to_string()))?
        .env(DEADLINE_ENV, deadline_secs(timeout).to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| fail(format!("its reader did not start: {e}")))?;
    let (Some(mut to), Some(from)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(fail("its reader started without pipes".into()));
    };
    // A reader that died early breaks this pipe; its missing answer says so.
    let _ = to.write_all(body).await;
    drop(to);
    let mut out = Vec::new();
    from.take(MAX_ANSWER_BYTES)
        .read_to_end(&mut out)
        .await
        .map_err(|e| fail(e.to_string()))?;
    let last = out.trim_ascii_end().rsplit(|b| *b == b'\n').next();
    match last.and_then(|line| serde_json::from_slice(line).ok()) {
        Some(Answer::Text(text)) => Ok(text),
        Some(Answer::Refused(why)) => Err(fail(why)),
        None => Err(fail(
            "its reader crashed or ran out of memory; look for an HTML version of it".into(),
        )),
    }
}

fn deadline_secs(timeout: Duration) -> u64 {
    timeout.as_secs().saturating_add(DEADLINE_MARGIN_SECS)
}

/// This binary again, as the reader. It gets no environment: search keys can
/// be in there, and a parser has no use for them.
fn reader() -> std::io::Result<tokio::process::Command> {
    // An update replaces this file while the gateway runs. Linux then reports
    // a path that no longer exists, but this link still opens the running file.
    #[cfg(target_os = "linux")]
    let this_binary = "/proc/self/exe";
    #[cfg(not(target_os = "linux"))]
    let this_binary = std::env::current_exe()?;
    let mut cmd = tokio::process::Command::new(this_binary);
    cmd.env_clear();
    // Windows cannot load its own libraries without this one.
    if let Some(root) = std::env::var_os("SystemRoot") {
        cmd.env("SystemRoot", root);
    }
    #[cfg(not(test))]
    cmd.arg(READ_PDF_FLAG);
    // The test harness owns the test binary's arguments, so a test stands in.
    #[cfg(test)]
    cmd.args(tests::READER_ARGS);
    Ok(cmd)
}

/// The reader process: a PDF on stdin, one [`Answer`] on stdout.
pub fn reader_main() -> ! {
    crate::mem_cap::limit(MAX_MEMORY_BYTES);
    let deadline = std::env::var(DEADLINE_ENV)
        .ok()
        .and_then(|secs| secs.parse().ok())
        .unwrap_or(DEFAULT_DEADLINE_SECS);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(deadline));
        std::process::exit(1);
    });
    let work = std::thread::Builder::new()
        .stack_size(STACK_BYTES)
        .spawn(|| {
            let mut body = Vec::new();
            let read = std::io::stdin()
                .take(MAX_PDF_BYTES as u64)
                .read_to_end(&mut body);
            let answer = match read
                .map_err(|e| e.to_string())
                .and_then(|_| extract(body, MAX_TEXT_BYTES))
            {
                Ok(text) => Answer::Text(text),
                Err(why) => Answer::Refused(why),
            };
            let line = serde_json::to_string(&answer).unwrap_or_default();
            let mut out = std::io::stdout();
            writeln!(out, "\n{line}").and_then(|()| out.flush())
        });
    let answered = matches!(work.map(|w| w.join()), Ok(Ok(Ok(()))));
    std::process::exit(i32::from(!answered))
}

fn extract(body: Vec<u8>, max_text: usize) -> Result<String, String> {
    use pdf_oxide::error::Error;
    let explain = |e: Error| match e {
        Error::EncryptedPdf => "it is password-protected".to_string(),
        other => {
            let reason: String = other.to_string().chars().take(MAX_REASON_CHARS).collect();
            format!("the file is damaged or not supported ({reason})")
        }
    };
    // Otherwise the parser drops them silently, and "a ≲ b" reads "a b".
    pdf_oxide::extractors::text::set_preserve_unmapped_glyphs(true);
    let cut_short = is_cut_short(&body);
    let doc = pdf_oxide::PdfDocument::from_bytes(body).map_err(explain)?;
    let pages = doc.page_count().map_err(explain)?;
    let mut text = String::new();
    let mut read = 0;
    let mut without_text = 0;
    let mut unreadable = false;
    let mut full = false;
    let mut first_error = None;
    for page in 0..pages.min(MAX_PAGES) {
        let part = match doc.extract_text(page) {
            Ok(part) => part,
            Err(e @ Error::EncryptedPdf) => return Err(explain(e)),
            Err(e) => {
                first_error.get_or_insert(e);
                String::new()
            }
        };
        let part = part.trim();
        read += 1;
        if part
            .chars()
            .all(|c| c.is_whitespace() || c == char::REPLACEMENT_CHARACTER)
        {
            unreadable |= !part.is_empty();
            without_text += 1;
            continue;
        }
        let gap = if text.is_empty() { "" } else { "\n\n" };
        let kept = start_of(part, max_text.saturating_sub(text.len() + gap.len()));
        if !kept.is_empty() {
            text.push_str(gap);
            text.push_str(kept.trim_end());
        }
        full = kept.len() < part.len();
        if full {
            break;
        }
    }
    if text.is_empty() {
        return Err(match first_error {
            Some(e) => explain(e),
            None if unreadable => "its fonts do not say which characters they show; look for \
                                   another version of it"
                .to_string(),
            None => "it has no text, so it is probably a scan; look for another version of it"
                .to_string(),
        });
    }
    // Said first, so whoever reads only the first part still learns of the gap.
    let mut notes = String::new();
    if cut_short {
        notes += "[This PDF is incomplete: its end is missing, so text may be missing or wrong.]\n";
    }
    if full {
        notes += &format!(
            "[The text stops on page {read} of {pages}: this PDF has more text than is read.]\n"
        );
    } else if read < pages {
        notes += &format!("[Only the first {read} of this PDF's {pages} pages were read.]\n");
    }
    if without_text > 0 {
        notes += &format!(
            "[{without_text} of the {read} pages read gave no text: blank, scanned or unreadable.]\n"
        );
    }
    let lost = text.matches(char::REPLACEMENT_CHARACTER).count();
    if lost > 0 {
        notes += &format!(
            "[Characters that could not be read: {lost}. Each is shown as {}; do not guess it.]\n",
            char::REPLACEMENT_CHARACTER
        );
    }
    if !notes.is_empty() {
        notes.push('\n');
    }
    Ok(notes + &text)
}

/// The longest start of `text` that fits in `max` bytes.
fn start_of(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
#[path = "pdf_tests.rs"]
pub(super) mod tests;
