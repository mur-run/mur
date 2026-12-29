use super::*;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const TIMEOUT: Duration = Duration::from_secs(5);

/// Paths the server was asked for, in order.
type Seen = Arc<Mutex<Vec<String>>>;

fn reply(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

fn redirect(to: &str) -> Vec<u8> {
    reply("301 Moved Permanently", &format!("Location: {to}\r\n"), b"")
}

/// Serve `route(path)` on loopback. Returns the base URL and the paths seen.
async fn serve(route: impl Fn(&str) -> Vec<u8> + Send + 'static) -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Seen::default();
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut req = Vec::new();
            let mut buf = [0u8; 1024];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match sock.read(&mut buf).await {
                    Ok(n) if n > 0 => req.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            let head = String::from_utf8_lossy(&req).to_string();
            let path = head.split(' ').nth(1).unwrap_or("").to_string();
            log.lock().unwrap().push(path.clone());
            let _ = sock.write_all(&route(&path)).await;
            let _ = sock.shutdown().await;
        }
    });
    (base, seen)
}

/// Stands in for the real screen: loopback is allowed, `/private` is refused.
async fn screen(raw: &str) -> Result<url::Url, GuardReject> {
    let url = url::Url::parse(raw).map_err(|_| GuardReject::BadScheme)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(GuardReject::BadScheme);
    }
    if url.path() == "/private" {
        return Err(GuardReject::PrivateAddress);
    }
    Ok(url)
}

async fn get(url: &str) -> Result<FetchResult, FetchError> {
    fetch_screened(url, TIMEOUT, screen).await
}

/// Fetch one canned reply and return why it was refused.
async fn refusal(raw: Vec<u8>) -> String {
    let (base, _) = serve(move |_| raw.clone()).await;
    match get(&base).await {
        Err(FetchError::Http(m)) => m,
        other => panic!("expected an Http failure, got {other:?}"),
    }
}

#[tokio::test]
async fn a_redirect_is_followed_and_the_final_url_reported() {
    let (base, _) = serve(|p| match p {
        "/a" => redirect("/b?x=1"),
        _ => reply("200 OK", "Content-Type: text/html\r\n", b"<p>landed</p>"),
    })
    .await;
    let page = get(&format!("{base}/a")).await.unwrap();
    assert_eq!(page.text, "landed");
    assert_eq!(page.url, format!("{base}/b?x=1"));
}

#[tokio::test]
async fn a_redirect_to_a_refused_address_is_never_requested() {
    let (base, seen) = serve(|_| redirect("/private")).await;
    let err = get(&format!("{base}/a")).await.unwrap_err();
    assert!(
        matches!(err, FetchError::Guard(GuardReject::PrivateAddress)),
        "{err:?}"
    );
    assert_eq!(*seen.lock().unwrap(), ["/a"]);
}

#[tokio::test]
async fn a_redirect_to_another_scheme_is_refused() {
    let (base, _) = serve(|_| redirect("file:///etc/passwd")).await;
    let err = get(&base).await.unwrap_err();
    assert!(
        matches!(err, FetchError::Guard(GuardReject::BadScheme)),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_redirect_loop_stops() {
    let (base, seen) = serve(|_| redirect("/again")).await;
    let err = get(&base).await.unwrap_err();
    assert!(
        matches!(&err, FetchError::Http(m) if m.contains("redirect")),
        "{err:?}"
    );
    assert_eq!(seen.lock().unwrap().len(), MAX_REDIRECTS + 1);
}

#[tokio::test]
async fn a_redirect_without_a_location_is_a_failure() {
    let m = refusal(reply("302 Found", "", b"")).await;
    assert!(m.contains("302"), "{m}");
}

#[tokio::test]
async fn an_error_page_is_a_failure_that_quotes_it() {
    for status in ["404 Not Found", "500 Internal Server Error"] {
        let m = refusal(reply(
            status,
            "Content-Type: text/html\r\n",
            b"<h1>No such paper</h1>",
        ))
        .await;
        assert!(m.contains(&status[..3]), "{m}");
        assert!(m.contains("No such paper"), "{m}");
    }
}

#[tokio::test]
async fn a_pdf_is_a_failure_however_it_is_labelled() {
    for headers in [
        "Content-Type: application/pdf\r\n",
        "Content-Type: application/octet-stream\r\n",
        "Content-Type: text/html\r\n",
        "",
    ] {
        let m = refusal(reply("200 OK", headers, b"%PDF-1.7\n\x00\x01binary")).await;
        assert!(m.contains("PDF"), "{headers:?}: {m}");
    }
}

#[tokio::test]
async fn other_binary_content_is_a_failure() {
    let m = refusal(reply("200 OK", "Content-Type: image/png\r\n", b"\x89PNG")).await;
    assert!(m.contains("image/png"), "{m}");
    refusal(reply("200 OK", "", b"ab\x00cd")).await;
}

#[tokio::test]
async fn a_page_with_no_text_is_a_failure() {
    let m = refusal(reply(
        "200 OK",
        "Content-Type: text/html\r\n",
        b"<div id=\"root\"></div>",
    ))
    .await;
    assert!(m.contains("render"), "{m}");
}

#[tokio::test]
async fn text_formats_are_kept() {
    for headers in [
        "Content-Type: text/plain; charset=utf-8\r\n",
        "Content-Type: Application/JSON\r\n",
        "Content-Type: application/ld+json\r\n",
        "Content-Type: application/atom+xml\r\n",
        "Content-Type: application/xhtml+xml\r\n",
        "Content-Type: application/octet-stream\r\n",
        "",
    ] {
        let (base, _) = serve(move |_| reply("200 OK", headers, b"short text")).await;
        let page = get(&base)
            .await
            .unwrap_or_else(|e| panic!("{headers:?}: {e:?}"));
        assert_eq!(page.text, "short text");
    }
}

#[tokio::test]
async fn scripts_and_styles_are_not_page_text() {
    let html = "<title>T</title><STYLE>p{color:red}</STYLE><script type=\"x\">if (a<b) {}</script>\
                <scripture>İ kept </scripture><p>body</p><script>never closed";
    let (base, _) =
        serve(move |_| reply("200 OK", "Content-Type: text/html\r\n", html.as_bytes())).await;
    assert_eq!(get(&base).await.unwrap().text, "T İ kept body");
}

#[tokio::test]
async fn a_page_with_only_a_title_and_script_is_a_failure() {
    let m = refusal(reply(
        "200 OK",
        "Content-Type: text/html\r\n",
        b"<title>Reddit</title><style>main{display:flex}</style><script>challenge()</script>",
    ))
    .await;
    assert!(m.contains("render"), "{m}");
}

#[tokio::test]
async fn a_script_tag_in_plain_text_is_not_cut_out() {
    let (base, _) = serve(|_| {
        reply(
            "200 OK",
            "Content-Type: text/plain\r\n",
            b"<script>x</script> y",
        )
    })
    .await;
    assert_eq!(get(&base).await.unwrap().text, "x y");
}
