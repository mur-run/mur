use super::*;

/// Runs [`stand_in_reader`] in a copy of this test binary.
pub(super) const READER_ARGS: [&str; 5] = [
    "fetcher::pdf::tests::stand_in_reader",
    "--exact",
    "--ignored",
    "--nocapture",
    "--test-threads=1",
];

#[test]
#[ignore = "the PDF reader process the other tests start"]
fn stand_in_reader() {
    reader_main();
}

/// A PDF with one page per item, each showing that text (nothing when empty).
pub(crate) fn pdf(pages: &[&str]) -> Vec<u8> {
    let kids: Vec<String> = (0..pages.len())
        .map(|i| format!("{} 0 R", 4 + 2 * i))
        .collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            kids.join(" "),
            pages.len()
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".into(),
    ];
    for (i, text) in pages.iter().enumerate() {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
             /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
            5 + 2 * i
        ));
        let content = match *text {
            "" => String::new(),
            shown => format!("BT /F1 12 Tf 72 720 Td ({shown}) Tj ET"),
        };
        objects.push(format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ));
    }
    let mut out = "%PDF-1.4\n".to_string();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out += &format!("{} 0 obj\n{body}\nendobj\n", i + 1);
    }
    let xref = out.len();
    let size = objects.len() + 1;
    out += &format!("xref\n0 {size}\n0000000000 65535 f \n");
    for at in offsets {
        out += &format!("{at:010} 00000 n \n");
    }
    out += &format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n");
    out.into_bytes()
}

async fn refused(body: &[u8]) -> String {
    match read(body).await {
        Err(FetchError::Http(m)) => m,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn every_page_is_read_in_order() {
    let text = read(&pdf(&["First page.", "Second page."])).await.unwrap();
    assert_eq!(text, "First page.\n\nSecond page.");
}

#[tokio::test]
async fn a_scan_is_a_failure_that_says_so() {
    let m = refused(&pdf(&["", ""])).await;
    assert!(m.contains("scan"), "{m}");
}

#[tokio::test]
async fn pages_without_text_are_reported() {
    let text = read(&pdf(&["Cover page.", "", ""])).await.unwrap();
    assert!(text.starts_with("[2 of the 3 pages"), "{text}");
    assert!(text.ends_with("Cover page."), "{text}");
}

#[tokio::test]
async fn pages_past_the_limit_are_reported() {
    let pages = vec!["Same."; MAX_PAGES + 1];
    let text = read(&pdf(&pages)).await.unwrap();
    let note = format!(
        "[Only the first {MAX_PAGES} of this PDF's {}",
        MAX_PAGES + 1
    );
    assert!(text.starts_with(&note), "{}", &text[..100]);
}

#[tokio::test]
async fn a_damaged_file_is_a_failure_that_says_so() {
    let m = refused(b"%PDF-1.7\n\x00\x01binary").await;
    assert!(m.contains("damaged"), "{m}");
}

#[tokio::test]
async fn a_pdf_without_its_end_is_reported() {
    let mut body = pdf(&["Kept."]);
    let end = body.windows(9).rposition(|w| w == b"startxref").unwrap();
    body.truncate(end);
    let text = read(&body).await.unwrap();
    assert!(text.starts_with("[This PDF is incomplete"), "{text}");
    assert!(text.ends_with("Kept."), "{text}");
}

#[test]
fn only_an_end_marker_at_the_end_counts() {
    let mut body = pdf(&["Whole."]);
    assert!(!is_cut_short(&body));
    body.resize(body.len() + 2 * PDF_END_WINDOW, b'\n');
    assert!(!is_cut_short(&body), "trailing blank space is harmless");
    body.resize(body.len() + 2 * PDF_END_WINDOW, b'x');
    assert!(is_cut_short(&body), "an early marker is not the end");
    assert!(is_cut_short(b""));
}

/// The test's name is how the copy of this binary finds it again.
#[test]
fn the_memory_ceiling_ends_only_the_process_that_set_it() {
    const COPY_ENV: &str = "MUR_TEST_MEMORY_CEILING";
    if std::env::var_os(COPY_ENV).is_some() {
        crate::mem_cap::limit(64 * 1024 * 1024);
        assert!(Vec::<u8>::new().try_reserve_exact(1024).is_ok());
        assert!(
            Vec::<u8>::new()
                .try_reserve_exact(128 * 1024 * 1024)
                .is_err()
        );
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "fetcher::pdf::tests::the_memory_ceiling_ends_only_the_process_that_set_it",
            "--exact",
        ])
        .env(COPY_ENV, "1")
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && log.contains("1 passed"), "{log}");
    assert!(
        Vec::<u8>::new()
            .try_reserve_exact(128 * 1024 * 1024)
            .is_ok()
    );
}

/// A research worker seals itself before it starts the gateway, so the reader
/// has to start inside that sandbox. A seal lasts for the life of the process,
/// so the test seals a copy of itself.
#[cfg(unix)]
#[test]
fn a_sealed_worker_can_read_a_pdf() {
    use mur_agent_runtime::sandbox;
    use mur_common::agent::{AgentProfile, NetworkOutboundMode, SpawnMode};
    const HOME_ENV: &str = "MUR_TEST_SEALED_PDF_HOME";
    let me = std::env::current_exe().unwrap();
    let Some(home) = std::env::var_os(HOME_ENV) else {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("agents/dr_worker_1")).unwrap();
        let out = std::process::Command::new(me)
            .args([
                "fetcher::pdf::tests::a_sealed_worker_can_read_a_pdf",
                "--exact",
                "--nocapture",
            ])
            .env(HOME_ENV, home.path())
            .output()
            .unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        let log = format!("{}{}", text(&out.stdout), text(&out.stderr));
        assert!(out.status.success() && log.contains("1 passed"), "{log}");
        return;
    };
    // What `mur deep-research setup` leaves in a worker's profile: it may
    // start the gateway, which here is this test binary.
    let mut ent = AgentProfile::default_for_tests().entitlements;
    ent.processes.spawn.mode = SpawnMode::Allowlist;
    ent.processes.spawn.allowed = vec![me.to_string_lossy().into_owned()];
    ent.network.outbound.mode = NetworkOutboundMode::ProxyOnly;
    let agent_home = std::path::Path::new(&home).join("agents/dr_worker_1");
    match sandbox::apply(&ent, &agent_home, &[], &[], &[]) {
        Ok(status) if status.enforcing => {}
        other => {
            assert!(
                std::env::var_os("MUR_TEST_REQUIRE_SANDBOX").is_none_or(|v| v != "1"),
                "no seal: {other:?}"
            );
            eprintln!("skipping: this machine cannot seal: {other:?}");
            return;
        }
    }
    // Built after the seal, so its threads are confined too.
    let text = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(read(&pdf(&["Sealed."])));
    assert_eq!(text.unwrap(), "Sealed.");
}
