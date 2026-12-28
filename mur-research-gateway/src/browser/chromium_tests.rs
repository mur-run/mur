use super::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

#[path = "sealed_tests.rs"]
mod sealed;

const TIMEOUT: Duration = Duration::from_secs(20);

fn args(proxy: Option<&Proxy>, configured: &str, sealed: bool) -> Vec<String> {
    launch_args(Path::new("/p"), proxy, configured, sealed)
}

fn has(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn message(result: Result<Page, FetchError>) -> String {
    match result {
        Err(FetchError::Http(m)) => m,
        other => panic!("{other:?}"),
    }
}

#[test]
fn chrome_is_one_process_without_graphics_only_inside_the_linux_sandbox() {
    for flag in ONE_PROCESS.into_iter().chain([NO_GRAPHICS]) {
        assert!(!has(&args(None, "", false), flag));
        assert_eq!(
            has(&args(None, "", true), flag),
            cfg!(target_os = "linux"),
            "{flag}"
        );
    }
}

#[test]
fn the_proxy_credentials_stay_off_the_command_line() {
    let proxy = parse_proxy("http://tok:x@127.0.0.1:5555").unwrap();
    assert_eq!((&*proxy.username, &*proxy.password), ("tok", "x"));
    let a = args(Some(&proxy), "", false);
    assert!(has(&a, "--proxy-server=http://127.0.0.1:5555"), "{a:?}");
    assert!(has(&a, "--proxy-bypass-list=<-loopback>"), "{a:?}");
    assert!(!a.iter().any(|x| x.contains("tok")), "{a:?}");
    assert!(!args(None, "", false).iter().any(|x| x.contains("proxy")));
}

#[test]
fn chromes_own_sandbox_is_off_only_when_sealed_or_asked_for() {
    assert!(!has(
        &args(None, DEFAULT_CHROME_STEALTH_ARGS, false),
        NO_SANDBOX
    ));
    assert!(has(
        &args(None, DEFAULT_CHROME_STEALTH_ARGS, true),
        NO_SANDBOX
    ));
    assert!(has(&args(None, "--no-sandbox", false), NO_SANDBOX));
    let once = args(None, "--no-sandbox", true);
    assert_eq!(once.iter().filter(|a| *a == NO_SANDBOX).count(), 1);
}

#[test]
fn no_debugging_port_is_ever_opened() {
    let a = args(None, DEFAULT_CHROME_STEALTH_ARGS, true);
    assert!(has(&a, "--remote-debugging-pipe"), "{a:?}");
    assert!(!a.iter().any(|x| x.contains("debugging-port")), "{a:?}");
}

/// A stand-in browser. It sits beside the test binary, a place that is allowed
/// to hold executables even when the tests themselves run in a sandbox.
fn script(body: &str) -> (tempfile::TempDir, String) {
    let here = std::env::current_exe().unwrap();
    let dir = tempfile::tempdir_in(here.parent().unwrap()).unwrap();
    let path = dir.path().join("browser");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let exe = path.to_string_lossy().into_owned();
    (dir, exe)
}

#[tokio::test]
async fn a_browser_that_dies_reports_its_own_last_words() {
    let (_dir, exe) = script("echo 'missing libnss3' >&2; exit 1");
    let got = render(&exe, "http://x/", None, "", TIMEOUT, async |_: &str| true).await;
    assert_eq!(message(got), "Chromium exited early: missing libnss3");
}

#[tokio::test]
async fn a_browser_it_may_not_run_names_the_grant() {
    let (_dir, exe) = script("exit 0");
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o644)).unwrap();
    let got = render(&exe, "http://x/", None, "", TIMEOUT, async |_: &str| true).await;
    let m = message(got);
    assert!(m.contains("deep-research setup"), "{m}");
}

#[tokio::test]
async fn a_silent_browser_is_stopped_at_the_timeout() {
    let (_dir, exe) = script("exec sleep 60");
    let started = std::time::Instant::now();
    let short = Duration::from_millis(300);
    let got = render(&exe, "http://x/", None, "", short, async |_: &str| true).await;
    assert_eq!(message(got), "Chromium timed out");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn a_bad_proxy_address_never_means_a_direct_connection() {
    let got = render(
        "/x",
        "http://x/",
        Some("::"),
        "",
        TIMEOUT,
        async |_: &str| true,
    )
    .await;
    assert!(message(got).contains("proxy address"));
}

/// An HTTP proxy that wants credentials and answers every request itself.
/// Returns its address and the request lines it accepted. An answer's status may
/// carry header lines of its own after a line break.
type Answer = Box<dyn Fn(&str) -> (&'static str, String) + Send + Sync>;

fn proxy_site(answer: Answer) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = format!("http://tok:x@{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let (log, answer) = (Arc::clone(&log), Arc::clone(&answer));
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                // "tok:x"
                let known = head.contains("Proxy-Authorization: Basic dG9rOng=");
                let (status, body) = if known {
                    let line = head.lines().next().unwrap_or_default().to_string();
                    let reply = answer(&line);
                    log.lock().unwrap().push(head);
                    reply
                } else {
                    ("407 Proxy Authentication Required", String::new())
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nProxy-Authenticate: Basic realm=\"t\"\r\n\
                     Content-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    (addr, seen)
}

fn installed() -> String {
    let dir = mur_common::chromium::system_browsers_dir().expect("browsers dir");
    let exe = mur_common::chromium::headless_shell_exe(&dir).expect("run `mur browser setup`");
    exe.to_string_lossy().into_owned()
}

/// The whole path against a real browser: proxy login, scripts, screening,
/// scripted redirect, User-Agent. `.test` never resolves, so only the proxy
/// can have answered.
#[tokio::test]
#[ignore = "needs the Chromium `mur browser setup` installs"]
async fn a_real_browser_reads_a_scripted_page_through_the_proxy() {
    let (proxy, seen) = proxy_site(Box::new(|line| {
        let body = if line.contains("/start") {
            "<script>location.href='/page'</script>".to_string()
        } else if line.contains("/page") {
            "<title>T</title><p id=o></p><img src='http://refused.test/i.png'>\
             <img src='http://127.0.0.1:9/i.png'>\
             <script>alert(1);o.textContent='sum '+(6*7)</script>"
                .to_string()
        } else {
            String::new()
        };
        ("200 OK", body)
    }));
    let page = render(
        &installed(),
        "http://site.test/start",
        Some(&proxy),
        DEFAULT_CHROME_STEALTH_ARGS,
        TIMEOUT,
        async |u: &str| u.starts_with("http://site.test/"),
    )
    .await
    .unwrap();
    assert_eq!(page.title.as_deref(), Some("T"));
    assert_eq!(page.text.trim(), "sum 42");
    let seen = seen.lock().unwrap().join("\n");
    assert!(!seen.contains("refused.test"), "{seen}");
    assert!(!seen.contains("127.0.0.1:9"), "{seen}");
    assert!(!seen.contains("HeadlessChrome"), "{seen}");
}

#[tokio::test]
#[ignore = "needs the Chromium `mur browser setup` installs"]
async fn a_real_browser_reports_an_error_page_as_a_failure() {
    let (proxy, _) = proxy_site(Box::new(|_| ("403 Forbidden", "<p>go away</p>".into())));
    let got = render(
        &installed(),
        "http://site.test/",
        Some(&proxy),
        DEFAULT_CHROME_STEALTH_ARGS,
        TIMEOUT,
        async |_: &str| true,
    )
    .await;
    assert!(message(got).contains("HTTP 403"));
}

/// Request screening sees HTTP only. Everything else a page can open a
/// connection with must be gone, in the page and in frames it makes.
#[tokio::test]
#[ignore = "needs the Chromium `mur browser setup` installs"]
async fn a_page_cannot_reach_a_local_service() {
    let local = TcpListener::bind("127.0.0.1:0").unwrap();
    local.set_nonblocking(true).unwrap();
    let target = local.local_addr().unwrap().to_string();
    let body = PROBE_PAGE.replace("TARGET", &target);
    let framed = body.clone();
    let (proxy, seen) = proxy_site(Box::new(move |line| {
        // The same probe again, inside a frame from another site.
        let frame = "<iframe src='http://other.test/'></iframe>";
        let top = line.contains("site.test");
        (
            "200 OK",
            if top {
                format!("{frame}{body}")
            } else {
                framed.clone()
            },
        )
    }));
    let page = render(
        &installed(),
        "http://site.test/",
        Some(&proxy),
        DEFAULT_CHROME_STEALTH_ARGS,
        TIMEOUT,
        async |u: &str| {
            ["http://site.test/", "http://other.test/", "blob:", "data:"]
                .iter()
                .any(|ok| u.starts_with(ok))
        },
    )
    .await
    .unwrap();
    assert!(page.text.contains("done"), "{}", page.text);
    // The probes really ran, and found no WebRTC anywhere.
    for gone in ["rtc", "rtc-frame", "rtc-srcdoc-loaded"] {
        let refused = format!("{gone} TypeError");
        assert!(page.text.contains(&refused), "{gone}: {}", page.text);
    }
    assert!(local.accept().is_err(), "connected directly: {}", page.text);
    let seen = seen.lock().unwrap().join("\n");
    assert!(!seen.contains("other.test"), "a framed site loaded: {seen}");
    assert!(!seen.contains(&target), "through the proxy: {}", page.text);
    assert!(
        !seen.contains("lan.test"),
        "through the proxy: {}",
        page.text
    );
}

/// A site reached without a proxy. Returns its address and the paths asked for.
fn direct_site(
    answer: impl Fn(&str) -> (String, Vec<u8>) + Send + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = format!("http://{}/", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            // Chrome opens spare connections and leaves them silent.
            let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
            let mut buf = [0u8; 8192];
            let Ok(n @ 1..) = stream.read(&mut buf) else {
                continue;
            };
            let head = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = head.split(' ').nth(1).unwrap_or_default().to_string();
            let (headers, body) = answer(&path);
            log.lock().unwrap().push(path);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(&body);
        }
    });
    (addr, seen)
}

/// Chrome loads speculation rules from outside the page, past the screening.
/// Without a proxy it connects straight to whatever address they name.
#[tokio::test]
#[ignore = "needs the Chromium `mur browser setup` installs"]
async fn speculation_rules_cannot_reach_a_local_service() {
    const HTML: &str = "Content-Type: text/html\r\n";
    for kind in ["prefetch", "prerender"] {
        for way in ["html", "script", "write", "twin", "header"] {
            let (local, reached) = direct_site(|_| (HTML.into(), b"secret".to_vec()));
            let rules = format!(
                r#"{{"{kind}":[{{"source":"list","urls":["{local}x"],"eagerness":"immediate"}}]}}"#
            );
            let tag = format!("<script type=speculationrules>{rules}</script>");
            let probe = match way {
                "html" => tag,
                "script" => format!(
                    "<script>const s=document.createElement('script');s.type='speculationrules';\
                     s.textContent='{rules}';document.head.append(s)</script>"
                ),
                "write" => format!(
                    "<script>document.write('{}')</script>",
                    tag.replace("</", "<\\/")
                ),
                // The same text as an ordinary script must not vouch for it.
                "twin" => format!("<script>{rules}</script>{tag}"),
                _ => String::new(),
            };
            let page = format!("{probe}{SOCKET_PAGE}");
            let by_header = way == "header";
            let (site, _) = direct_site(move |path| match path {
                "/rules" => (
                    "Content-Type: application/speculationrules+json\r\n".into(),
                    rules.clone().into(),
                ),
                "/" if by_header => (
                    format!("{HTML}Speculation-Rules: \"/rules\"\r\n"),
                    page.clone().into(),
                ),
                "/" => (HTML.into(), page.clone().into()),
                _ => (HTML.into(), Vec::new()),
            });
            let got = render(&installed(), &site, None, "", TIMEOUT, async |u: &str| {
                u.starts_with(&site)
            })
            .await
            .unwrap();
            assert!(got.text.contains("done"), "{kind} {way}: {}", got.text);
            let reached = reached.lock().unwrap();
            assert!(reached.is_empty(), "{kind} by {way}: {reached:?}");
        }
    }
}

/// Allowing scripts by hash must not cost a page the scripts it came with.
#[tokio::test]
#[ignore = "needs the Chromium `mur browser setup` installs"]
async fn a_pages_own_scripts_still_run() {
    let html = "<p id=o></p>\r\n<script>\r\no.textContent='中文'\r\n</script>\
                <script src=/app.js></script>\
                <img src='data:,' onerror=\"o.textContent+=' handler'\">";
    for (label, encoding) in [("utf-8", encoding_rs::UTF_8), ("big5", encoding_rs::BIG5)] {
        let (site, _) = direct_site(move |path| match path {
            "/" => (
                format!("Content-Type: text/html; charset={label}\r\n"),
                encoding.encode(html).0.into_owned(),
            ),
            _ => (
                "Content-Type: text/javascript\r\n".into(),
                b"o.textContent+=' file'".to_vec(),
            ),
        });
        let got = render(&installed(), &site, None, "", TIMEOUT, async |_: &str| true)
            .await
            .unwrap();
        for part in ["中文", "file", "handler"] {
            assert!(got.text.contains(part), "{label} {part}: {}", got.text);
        }
    }
}

/// A 3xx answer that sends the browser nowhere is shown as a page, scripts and
/// all, so it needs the policy as much as a 200 does. Statuses without a
/// standard name are here because Chrome will not take one back unnamed.
#[tokio::test]
#[ignore = "needs the Chromium `mur browser setup` installs"]
async fn a_3xx_page_that_goes_nowhere_is_guarded_too() {
    for status in [
        "300 Multiple Choices",
        "302 Found",
        "302 Found\r\nLocation: ",
        "302 Found\r\nLocation:  \t",
        "302 Found\r\nLocation: \r\nLocation: ",
        "300 Multiple Choices\r\nLocation: /elsewhere",
        "399 Odd",
        "399 ",
    ] {
        let (proxy, seen) = proxy_site(Box::new(move |_| (status, SOCKET_PAGE.into())));
        let got = render(
            &installed(),
            "http://site.test/",
            Some(&proxy),
            DEFAULT_CHROME_STEALTH_ARGS,
            TIMEOUT,
            async |_: &str| true,
        )
        .await;
        let page = got.unwrap_or_else(|e| panic!("{status:?}: {e:?}"));
        assert!(page.text.contains("done"), "{status:?}: {}", page.text);
        let seen = seen.lock().unwrap().join("\n");
        assert!(!seen.contains("lan.test"), "{status:?}: {seen}");
    }
}

/// Some sites refuse with a status of their own. That is an answer, not a hang.
#[tokio::test]
#[ignore = "needs the Chromium `mur browser setup` installs"]
async fn a_made_up_error_status_is_reported_not_waited_out() {
    let (proxy, seen) = proxy_site(Box::new(|_| ("999 Request denied", SOCKET_PAGE.into())));
    let got = render(
        &installed(),
        "http://site.test/",
        Some(&proxy),
        DEFAULT_CHROME_STEALTH_ARGS,
        TIMEOUT,
        async |_: &str| true,
    )
    .await;
    let m = message(got);
    assert!(m.contains("HTTP 999"), "{m}");
    assert!(!seen.lock().unwrap().join("\n").contains("lan.test"));
}

#[tokio::test]
#[ignore = "needs the Chromium `mur browser setup` installs"]
async fn a_real_redirect_is_followed_and_its_target_screened() {
    for (status, reached) in [
        ("302 Found\r\nLocation: /page", true),
        ("308 Permanent Redirect\r\nLocation: /page", true),
        ("302 Found\r\nLocation: \r\nLocation: /page", false),
        ("302 Found\r\nLocation: http://refused.test/", false),
        ("302 Found\r\nLocation: http://[", false),
        ("302 Found\r\nLocation: data:text/html,arrived", false),
    ] {
        let (proxy, seen) = proxy_site(Box::new(move |line| {
            if line.contains("/start") {
                (status, SOCKET_PAGE.into())
            } else {
                ("200 OK", "<p>arrived</p>".into())
            }
        }));
        let got = render(
            &installed(),
            "http://site.test/start",
            Some(&proxy),
            DEFAULT_CHROME_STEALTH_ARGS,
            TIMEOUT,
            async |u: &str| u.starts_with("http://site.test/"),
        )
        .await;
        let arrived = matches!(&got, Ok(page) if page.text.contains("arrived"));
        assert_eq!(arrived, reached, "{status:?}: {got:?}");
        let seen = seen.lock().unwrap().join("\n");
        assert!(!seen.contains("refused.test"), "{status:?}: {seen}");
        assert!(!seen.contains("lan.test"), "{status:?}: {seen}");
    }
}

const SOCKET_PAGE: &str = "<p id=o></p><script>\
    try{new WebSocket('ws://lan.test/ws')}catch(e){}\
    setTimeout(()=>{o.textContent='done'},1000);\
    const busy=setInterval(()=>fetch('/busy?'+Math.random()).catch(()=>{}),100);\
    setTimeout(()=>clearInterval(busy),1200)</script>";

const PROBE_PAGE: &str = r#"<p id=o></p><iframe srcdoc="<script>
try{new WebSocket('ws://lan.test/srcdoc')}catch(e){}</script>"></iframe><script>
const busy=setInterval(()=>fetch('/busy?'+Math.random()).catch(()=>{}),100);
const out=[]; const t=(n,f)=>{try{f();out.push(n+' ran')}catch(e){out.push(n+' '+e.name)}};
fetch('http://TARGET/fetch').catch(()=>{});
t('ws',()=>new WebSocket('ws://TARGET/ws'));
t('ws-name',()=>new WebSocket('ws://lan.test/ws'));
t('frame',()=>{const f=document.createElement('iframe');document.body.append(f);
  new f.contentWindow.WebSocket('ws://lan.test/frame')});
t('window',()=>new (window.open('about:blank').WebSocket)('ws://lan.test/window'));
t('worker',()=>new Worker(URL.createObjectURL(new Blob(
  ["new WebSocket('ws://lan.test/worker');fetch('http://lan.test/worker')"]))));
t('shared',()=>new SharedWorker(URL.createObjectURL(new Blob(
  ["new WebSocket('ws://lan.test/shared');fetch('http://lan.test/shared')"]))));
t('popup',()=>window.open('http://TARGET/popup').location);
t('data',()=>{const f=document.createElement('iframe');
  f.src="data:text/html,<script>new WebSocket('ws://TARGET/data')<\/script>";
  document.body.append(f)});
t('transport',()=>new WebTransport('https://TARGET/wt'));
const rtc=w=>{const c=new w.RTCPeerConnection({iceServers:[
  {urls:'turn:TARGET?transport=tcp',username:'a',credential:'b'}]});
  c.createDataChannel('x');c.createOffer().then(d=>c.setLocalDescription(d))};
t('rtc',()=>rtc(window));
t('rtc-frame',()=>{const f=document.createElement('iframe');document.body.append(f);
  rtc(f.contentWindow)});
t('rtc-srcdoc',()=>{const f=document.createElement('iframe');f.srcdoc='<p>x';
  f.onload=()=>t('rtc-srcdoc-loaded',()=>rtc(f.contentWindow));document.body.append(f)});
setTimeout(()=>{clearInterval(busy);o.textContent='done '+out.join(', ')},1500);
</script>"#;
