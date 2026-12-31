//! The PDF reader as shipped: the real binary, started with `--read-pdf`.
//! The unit tests start a stand-in, so only these cover its `main`.

use pdf_oxide::writer::{DocumentBuilder, PageSize};
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn reader(deadline_secs: u64) -> Child {
    Command::new(env!("CARGO_BIN_EXE_mur-research-gateway"))
        .arg("--read-pdf")
        .env("MUR_PDF_READER_DEADLINE_SECS", deadline_secs.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// Whether the reader succeeded, and what it printed.
fn answer(body: &[u8]) -> (bool, String) {
    let mut child = reader(100);
    // A reader that dies early breaks the pipe.
    let _ = child.stdin.take().unwrap().write_all(body);
    let mut out = String::new();
    let mut from = child.stdout.take().unwrap();
    from.read_to_string(&mut out).unwrap();
    (child.wait().unwrap().success(), out.trim().to_string())
}

fn one_page(text: &str) -> DocumentBuilder {
    let mut doc = DocumentBuilder::new();
    doc.page(PageSize::A4).at(72.0, 700.0).text(text).done();
    doc
}

#[test]
fn a_pdf_is_answered_with_its_text() {
    let (ok, out) = answer(&one_page("Shipped.").build().unwrap());
    assert!(ok, "{out}");
    assert_eq!(out, r#"{"Text":"Shipped."}"#);
}

#[test]
fn a_password_protected_pdf_is_refused_as_such() {
    let body = one_page("Secret.").to_bytes_encrypted("user", "owner");
    let (_, out) = answer(&body.unwrap());
    assert!(out.starts_with(r#"{"Refused""#), "{out}");
    assert!(out.contains("password-protected"), "{out}");
}

/// Small enough to download, but its page unpacks to more than the reader may
/// hold.
#[test]
fn a_pdf_that_unpacks_past_the_memory_ceiling_ends_the_reader() {
    const STREAMS: usize = 3;
    // Run-length encoding: each pair of bytes becomes 128 spaces.
    let packed = [129, b' '].repeat(200 * 1024 * 1024 / 128);
    let refs: String = (0..STREAMS).map(|i| format!("{} 0 R ", 4 + i)).collect();
    let mut body = format!(
        "%PDF-1.4\n1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n\
         2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n\
         3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
         /Contents [{refs}] >>\nendobj\n"
    )
    .into_bytes();
    for i in 0..STREAMS {
        body.extend(
            format!(
                "{} 0 obj\n<< /Length {} /Filter /RunLengthDecode >>\nstream\n",
                4 + i,
                packed.len()
            )
            .bytes(),
        );
        body.extend(&packed);
        body.extend(b"\nendstream\nendobj\n");
    }
    // No cross-reference table: the parser finds the objects by scanning.
    body.extend(b"trailer\n<< /Size 7 /Root 1 0 R >>\n%%EOF\n");
    let (ok, out) = answer(&body);
    assert!(!ok && out.is_empty(), "{ok} {out}");
}

/// Its gateway was killed: nobody is left to stop it.
#[test]
fn a_reader_past_its_deadline_ends_itself() {
    let mut child = reader(1);
    // Held open, so the reader is still waiting for the file.
    let _to = child.stdin.take();
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(20) {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(!status.success());
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    panic!("the reader outlived its deadline");
}
