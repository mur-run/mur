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
async fn a_pdf_is_read_however_it_is_labelled() {
    for headers in [
        "Content-Type: application/pdf\r\n",
        "Content-Type: application/octet-stream\r\n",
        "Content-Type: text/html\r\n",
        "",
    ] {
        let raw = reply("200 OK", headers, &pdf::tests::pdf(&["Attention."]));
        let (base, _) = serve(move |_| raw.clone()).await;
        let page = get(&base).await.unwrap();
        assert_eq!(page.text, "Attention.", "{headers:?}");
    }
    let m = refusal(reply("200 OK", "", b"%PDF-1.7\n\x00\x01binary")).await;
    assert!(m.contains("PDF"), "{m}");
}

#[tokio::test]
async fn only_a_pdf_may_pass_the_page_size_cap() {
    let mut body = pdf::tests::pdf(&["Large."]);
    // Trailing filler: still a valid PDF, now over the cap for a page.
    body.resize(MAX_BODY_BYTES + 1, b'\n');
    let html = vec![b'a'; MAX_BODY_BYTES + 1];
    let (base, _) = serve(move |p| match p {
        "/pdf" => reply("200 OK", "", &body),
        _ => reply("200 OK", "Content-Type: text/html\r\n", &html),
    })
    .await;
    // Not asserted to succeed: a parser may want its trailer near the end.
    let pdf = get(&format!("{base}/pdf")).await;
    assert!(!matches!(pdf, Err(FetchError::TooLarge)), "{pdf:?}");
    let page = get(&format!("{base}/html")).await;
    assert!(matches!(page, Err(FetchError::TooLarge)), "{page:?}");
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

/// Fetch one page served with this Content-Type.
async fn page(content_type: &str, body: &[u8]) -> FetchResult {
    let raw = reply("200 OK", &format!("Content-Type: {content_type}\r\n"), body);
    let (base, _) = serve(move |_| raw.clone()).await;
    get(&base).await.unwrap()
}

async fn html_text(body: &str) -> String {
    page("text/html", body.as_bytes()).await.text
}

#[tokio::test]
async fn a_less_than_sign_in_plain_text_or_json_is_kept() {
    for (kind, body) in [
        ("text/plain", "if x < 5:\n    <script>y</script> &lt;"),
        ("application/json", r#"{"a":"x < 5","b":"<b>kept</b>"}"#),
        ("application/octet-stream", "a <b c"),
    ] {
        assert_eq!(page(kind, body.as_bytes()).await.text, body);
    }
}

#[tokio::test]
async fn a_less_than_sign_in_html_text_is_kept() {
    assert_eq!(
        html_text("<p>x < 5 and 1<2</p> end").await,
        "x < 5 and 1<2 end"
    );
}

#[tokio::test]
async fn a_comment_hides_only_itself() {
    for comment in [
        "<!-- <script> -->",
        "<!-- old <style> > <!-- -->",
        "<!-->",
        "<!-- it's -->",
        "<!-- x --!>",
        "<!----!>",
        "<!--!> <b>hidden</b> -->",
        "<!--- x --->",
    ] {
        let html = format!("<p>before</p> {comment} <p>after</p>");
        assert_eq!(html_text(&html).await, "before after", "{comment}");
    }
    // Inside a script, `<!--` does not start one.
    let html = "<script><!-- x</script><p>after</p>";
    assert_eq!(html_text(html).await, "after");
}

#[tokio::test]
async fn quotes_in_tags_follow_the_attribute() {
    let html = r#"<a title="a > b">one</a> <a title=it's>two</a> <a title = 'x>y'>three</a>"#;
    assert_eq!(html_text(html).await, "one two three");
}

#[tokio::test]
async fn character_references_are_decoded_once() {
    let html = "<title>A &amp; B</title> <p>x &lt; 5 &amp;lt; it&apos;s &#20013;&#x6587; AT&T a&nbsp;b &zzz;</p>";
    let page = page("text/html", html.as_bytes()).await;
    assert_eq!(page.title.as_deref(), Some("A & B"));
    assert_eq!(page.text, "A & B x < 5 &lt; it's 中文 AT&T a b &zzz;");
}

#[tokio::test]
async fn a_title_is_found_whatever_its_tag_looks_like() {
    let html = "<!-- <title>no</title> --><TITLE lang=en>yes</TITLE><p>x</p>";
    let page = page("text/html", html.as_bytes()).await;
    assert_eq!(page.title.as_deref(), Some("yes"));
}

#[tokio::test]
async fn the_declared_encoding_is_used() {
    use encoding_rs::{BIG5, SHIFT_JIS};
    for (kind, encoding, html) in [
        ("text/html; charset=Big5", BIG5, "<p>中文內容</p>"),
        (
            "text/html",
            BIG5,
            "<meta http-equiv=Content-Type content=\"text/html; charset=big5\"><p>中文內容</p>",
        ),
        (
            "text/html",
            SHIFT_JIS,
            "<?xml version=\"1.0\" encoding=\"Shift_JIS\"?><p>中文內容</p>",
        ),
        ("text/plain; charset=big5", BIG5, "中文內容"),
        // How the Taiwan Stock Exchange labels its pages.
        ("text/html;charset=MS950", BIG5, "<p>中文內容</p>"),
    ] {
        let body = encoding.encode(html).0.into_owned();
        assert_eq!(page(kind, &body).await.text, "中文內容", "{kind} {html}");
    }
}

#[tokio::test]
async fn an_encoding_named_in_plain_text_is_not_a_declaration() {
    let body = "charset=big5 中文";
    assert_eq!(page("text/plain", body.as_bytes()).await.text, body);
}

#[tokio::test]
async fn a_page_in_an_undeclared_encoding_is_a_failure() {
    let markup = "<div class=\"a-long-class-name\">".repeat(50);
    let html = format!("{markup}<p>中文內容</p>");
    let body = encoding_rs::BIG5.encode(&html).0.into_owned();
    let m = refusal(reply("200 OK", "Content-Type: text/html\r\n", &body)).await;
    assert!(m.contains("encoding"), "{m}");
}

#[tokio::test]
async fn a_stray_bad_byte_is_not_a_failure() {
    let page = page(
        "text/html",
        b"<p>A long enough sentence about a caf\xe9.</p>",
    )
    .await;
    assert!(page.text.starts_with("A long enough"), "{}", page.text);
}

#[tokio::test]
async fn a_page_that_only_asks_for_javascript_is_a_failure() {
    for html in [
        "<noscript>You need to enable JavaScript to run this app.</noscript><div id=root></div>",
        "<title>App</title><noscript>Turn it on.</noscript><div id=root></div>",
        "<p>請啟用 JavaScript</p><script src=a.js></script>",
        // x.com, shortened only in its links.
        "<title>X</title><script>x</script><h1>JavaScript is not available.</h1><p>We’ve \
         detected that JavaScript is disabled in this browser. Please enable JavaScript or \
         switch to a supported browser to continue using x.com. You can see a list of \
         supported browsers in our Help Center.</p><p>Help Center</p><p>Terms of Service \
         Privacy Policy Cookie Policy Imprint Ads info © 2026 X Corp.</p>",
    ] {
        let m = refusal(reply(
            "200 OK",
            "Content-Type: text/html\r\n",
            html.as_bytes(),
        ))
        .await;
        assert!(m.contains("render: true"), "{html}: {m}");
    }
}

#[tokio::test]
async fn a_real_page_that_mentions_javascript_is_kept() {
    let long = "word ".repeat(MIN_CONTENT_CHARS);
    for html in [
        "<p>JavaScript is a language.</p>".to_string(),
        format!("<script>x</script><p>JavaScript {long}</p>"),
        format!("<noscript>{long}</noscript>"),
        "<noscript>Enable JavaScript</noscript><p>Short but real.</p>".to_string(),
    ] {
        assert!(!html_text(&html).await.is_empty());
    }
}

#[tokio::test]
async fn xml_text_and_cdata_are_kept() {
    let xml = "<rss><title><![CDATA[A < B]]></title> <style>kept</style> <x>1 &lt; 2</x></rss>";
    let page = page("application/rss+xml", xml.as_bytes()).await;
    assert_eq!(page.text, "A < B kept 1 < 2");
}

#[tokio::test]
async fn cells_and_blocks_are_separated_but_words_are_not_split() {
    let html = "<title>T</title><tr><td>TW0001111003</td><td>1982/11/24</td></tr>\
                <li>one<li>t<b>w</b>o<br/>H<sub>2</sub>O";
    assert_eq!(
        html_text(html).await,
        "T TW0001111003 1982/11/24 one two H2O"
    );
    let xml = page("text/xml", b"<r><a>1</a><b>2</b></r>").await;
    assert_eq!(xml.text, "1 2");
}

#[tokio::test]
async fn a_self_closed_element_hides_nothing_in_xhtml() {
    let xhtml = "<html><head><title/><script src='a.js'/><style /></head>\
                 <body><noscript/><p>one</p><script>x</script><p>two</p></body></html>";
    let page = page("application/xhtml+xml", xhtml.as_bytes()).await;
    assert_eq!(page.text, "one two");
}

#[tokio::test]
async fn a_self_closed_script_stays_open_in_html() {
    // As in a browser, which ignores the `/` there.
    let html = "<p>one</p><script src='a.js'/>x()</script><p>two</p>";
    assert_eq!(html_text(html).await, "one two");
}

#[tokio::test]
async fn a_script_with_its_own_charset_does_not_garble_the_page() {
    for charset in ["iso-8859-1", "big5"] {
        let html = format!("<script src=a.js charset={charset}></script><p>中文內容</p>");
        assert_eq!(html_text(&html).await, "中文內容", "{charset}");
    }
}
