// mur-research-gateway/src/browser/chromium.rs
//
// The Chrome tier, driven by MUR itself over a pipe. Reads one page and exits.
//
// Why a pipe and not `agent-browser`: that wrapper controls Chrome through a
// random loopback port, and a worker's sandbox only allows named ports.
// `--remote-debugging-pipe` speaks the same protocol (CDP, NUL-separated JSON)
// over file descriptors 3 and 4, so no port is opened at all. The browser is
// the one `mur browser` already installs.
//
// The page is untrusted and must not reach local services. Every HTTP request
// a page makes is screened here before it leaves (`allow`). Screening cannot
// see WebSocket, WebRTC, WebTransport or speculative loads, so `PAGE_POLICY`,
// `REMOVE_WEBRTC` and `inline_scripts` take those away. The worker's kernel sandbox still applies underneath.

use super::{inline_scripts, spawn_error_message};
use crate::config::DEFAULT_CHROME_STEALTH_ARGS;
use crate::fetcher::{FetchError, MAX_BODY_BYTES};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::Instant;

/// Longest wait for the network to go quiet once the document is parsed. Some
/// pages never go quiet (polling, ads); their text is read anyway.
const SETTLE: Duration = Duration::from_secs(10);

/// How long the browser gets to exit by itself before it is killed.
const CLOSE_GRACE: Duration = Duration::from_secs(2);

/// Largest single protocol message. JSON can spend six bytes on one (`\u00e9`).
const MAX_MESSAGE_BYTES: usize = MAX_BODY_BYTES * 6;

/// Bytes of the browser's own log kept to explain a failed launch.
const MAX_LOG_BYTES: u64 = 16 * 1024;

/// Added to every document, and inherited by the frames it creates: no
/// WebSocket, no workers, no popups, no framed sites. The text we read never
/// includes a frame's, so nothing is lost with them.
const PAGE_POLICY: &str = "connect-src http: https: data: blob:; worker-src 'none'; \
     frame-src 'none'; object-src 'none'; sandbox allow-scripts allow-same-origin allow-forms";

/// Runs in every frame before the page's own scripts. No policy header or
/// launch flag turns WebRTC off in Chrome, and it can dial any address.
const REMOVE_WEBRTC: &str = "for (const n of ['RTCPeerConnection', 'webkitRTCPeerConnection', \
     'WebTransport']) delete globalThis[n];";

const NO_SANDBOX: &str = "--no-sandbox";
/// Chrome's helper processes read all of `/proc` as they start and abort when
/// they cannot. The worker's Linux sandbox grants only the worker's own entry,
/// and opening the rest would show it other processes' data. So Chrome runs as
/// one process there; the worker's sandbox is what confines it.
const ONE_PROCESS: [&str; 2] = ["--single-process", "--no-zygote"];
/// Starting graphics lists the PCI devices under `/sys`. The worker's Linux
/// sandbox denies that, and the PCI library then exits the whole process.
/// Reading a page's text needs no graphics. `--disable-gpu` is not enough: it
/// still allows software rendering, which lists the devices too.
const NO_GRAPHICS: &str = "--use-gl=disabled";

/// Puts the pipes on descriptors 3 and 4, where Chrome expects them, then
/// becomes the browser. The shell does this so no `unsafe` fork hook has to.
const LAUNCH: &str = r#"exec "$0" "$@" 3<&0 4>&1 </dev/null >/dev/null"#;

const READ_PAGE: &str =
    "({title: document.title, text: document.body ? document.body.innerText : ''})";

/// A page as the browser showed it.
#[derive(Debug, PartialEq)]
pub struct Page {
    pub title: Option<String>,
    pub text: String,
}

/// The gateway's proxy, split the way Chrome needs it: the address goes on the
/// command line, the credentials answer an auth challenge.
#[derive(Debug, PartialEq)]
struct Proxy {
    server: String,
    username: String,
    password: String,
}

fn parse_proxy(raw: &str) -> Option<Proxy> {
    let u = url::Url::parse(raw).ok()?;
    let port = u.port_or_known_default()?;
    Some(Proxy {
        server: format!("{}://{}:{port}", u.scheme(), u.host_str()?),
        username: u.username().to_string(),
        password: u.password().unwrap_or_default().to_string(),
    })
}

/// Chrome's command line. Pure, so the security-relevant flags are testable.
fn launch_args(
    profile_dir: &Path,
    proxy: Option<&Proxy>,
    configured: &str,
    sealed: bool,
) -> Vec<String> {
    let mut args: Vec<String> = [
        "--headless",
        "--remote-debugging-pipe",
        "--no-first-run",
        "--disable-background-networking",
        "--disable-component-update",
        "--disable-dev-shm-usage",
        "--mute-audio",
        "--use-mock-keychain",
        "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
    ]
    .map(String::from)
    .to_vec();
    args.push(format!("--user-data-dir={}", profile_dir.display()));
    if let Some(p) = proxy {
        args.push(format!("--proxy-server={}", p.server));
        // Chrome skips the proxy for loopback unless told not to.
        args.push("--proxy-bypass-list=<-loopback>".into());
    }
    // Chrome's own sandbox cannot start inside the worker's, so it is off
    // there. Anywhere else it stays on unless the operator turned it off: the
    // built-in default lists the flag for `agent-browser`, which is no choice.
    let is_default = configured.trim() == DEFAULT_CHROME_STEALTH_ARGS;
    let extra = configured.split(',').map(str::trim);
    args.extend(
        extra
            .filter(|a| !a.is_empty())
            .filter(|a| !is_default || *a != NO_SANDBOX)
            .map(String::from),
    );
    if sealed && !args.iter().any(|a| a == NO_SANDBOX) {
        args.push(NO_SANDBOX.into());
    }
    if sealed && cfg!(target_os = "linux") {
        args.extend(ONE_PROCESS.map(String::from));
        args.push(NO_GRAPHICS.into());
    }
    args.push("about:blank".into());
    args
}

/// Render `url` in the Chromium at `exe` and return its title and text.
///
/// `allow` is asked about every request the page makes, the first one and its
/// redirects included. An HTTP status of 400 or above is a failure.
pub async fn render(
    exe: &str,
    url: &str,
    proxy: Option<&str>,
    configured_args: &str,
    timeout: Duration,
    allow: impl AsyncFn(&str) -> bool,
) -> Result<Page, FetchError> {
    let proxy = match proxy {
        Some(raw) => {
            // Never fall back to a direct connection.
            Some(parse_proxy(raw).ok_or_else(|| fail("the proxy address is not a valid URL"))?)
        }
        None => None,
    };
    let sealed = std::env::var(mur_common::chromium::SEALED_ENV).ok();
    let sealed = mur_common::chromium::sealed_marker(sealed.as_deref());
    let profile = tempfile::Builder::new()
        .prefix("mur-render-")
        .tempdir()
        .map_err(|e| fail(format!("no temporary directory for Chromium: {e}")))?;
    let args = launch_args(profile.path(), proxy.as_ref(), configured_args, sealed);

    let mut child = Command::new("/bin/sh")
        .args(["-c", LAUNCH, exe])
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| FetchError::Http(spawn_error_message("/bin/sh", &e)))?;
    let log = child.stderr.take().map(|mut pipe| {
        tokio::spawn(async move {
            let mut kept = Vec::new();
            let _ = (&mut pipe).take(MAX_LOG_BYTES).read_to_end(&mut kept).await;
            // Keep draining: a full pipe would stall the browser.
            let _ = tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await;
            String::from_utf8_lossy(&kept).into_owned()
        })
    });
    let (Some(to), Some(from)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(fail("Chromium started without its control pipes"));
    };
    let mut session = Session::new(to, from, proxy, allow);
    let result = tokio::time::timeout(timeout, session.read_page(url)).await;
    let result = match result {
        Ok(Err(Stop::Closed)) => Err(launch_failure(exe, &mut child, log).await),
        Ok(Err(Stop::Failed(e))) => Err(e),
        Ok(Ok(page)) => Ok(page),
        Err(_) => Err(fail("Chromium timed out")),
    };
    // Exit first, delete the profile second: a live browser would recreate it.
    let _ = tokio::time::timeout(CLOSE_GRACE, async {
        let _ = session.send("Browser.close", json!({})).await;
        let _ = child.wait().await;
    })
    .await;
    let _ = child.kill().await;
    result
}

fn fail(msg: impl Into<String>) -> FetchError {
    FetchError::Http(msg.into())
}

/// The browser went away before the page was read: say why.
async fn launch_failure(
    exe: &str,
    child: &mut Child,
    log: Option<tokio::task::JoinHandle<String>>,
) -> FetchError {
    let _ = child.kill().await;
    // The launching shell words a refused start differently on every system, so
    // start the binary directly and read the real error.
    let probe = Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn();
    if let Err(e) = probe {
        return FetchError::Http(spawn_error_message(exe, &e));
    }
    let log = match log {
        Some(task) => tokio::time::timeout(CLOSE_GRACE, task)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        None => String::new(),
    };
    let last = log.lines().rfind(|l| !l.trim().is_empty());
    fail(format!(
        "Chromium exited early: {}",
        last.unwrap_or("it printed no reason").trim()
    ))
}

/// Why a session ended without a page.
enum Stop {
    /// The browser closed its end of the pipe.
    Closed,
    Failed(FetchError),
}

impl From<FetchError> for Stop {
    fn from(e: FetchError) -> Self {
        Stop::Failed(e)
    }
}

impl From<std::io::Error> for Stop {
    fn from(_: std::io::Error) -> Self {
        Stop::Closed
    }
}

/// Whether Chrome will follow this response instead of showing it. Any other
/// 3xx, including one whose `Location` is empty, is a page whose scripts run.
fn is_redirect(paused: &Value) -> bool {
    let follows = matches!(
        paused["responseStatusCode"].as_u64(),
        Some(301 | 302 | 303 | 307 | 308)
    );
    let mut headers = paused["responseHeaders"].as_array().into_iter().flatten();
    follows
        && headers.any(|h| {
            let is = |field: &str| h[field].as_str().unwrap_or_default().trim();
            is("name").eq_ignore_ascii_case("location") && !is("value").is_empty()
        })
}

/// The reply that gives a paused document back with [`PAGE_POLICY`] added. The
/// site's own policy headers stay: a browser enforces all of them.
fn guarded_response(paused: &Value) -> Value {
    // Chrome hands the body over decoded, so the first three no longer describe
    // it. The last names URLs to load where screening cannot see them.
    let dropped = [
        "content-encoding",
        "content-length",
        "transfer-encoding",
        "speculation-rules",
    ];
    let mut headers = paused["responseHeaders"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    headers.retain(|h| {
        let name = h["name"].as_str().unwrap_or_default();
        !dropped.iter().any(|s| name.eq_ignore_ascii_case(s))
    });
    headers.push(policy_header(PAGE_POLICY));
    // Chrome fills in the phrase of a standard status and refuses any other
    // status without one, which would leave the page waiting for good.
    let phrase = paused["responseStatusText"]
        .as_str()
        .filter(|t| !t.is_empty())
        .unwrap_or("Unknown");
    json!({
        "requestId": paused["requestId"],
        "responseCode": paused["responseStatusCode"],
        "responsePhrase": phrase,
        "responseHeaders": headers,
    })
}

fn policy_header(value: &str) -> Value {
    json!({"name": "Content-Security-Policy", "value": value})
}

/// Put `body` into a [`guarded_response`], and allow the scripts it came with.
fn add_body(reply: &mut Value, body: Vec<u8>) {
    if let Some(headers) = reply["responseHeaders"].as_array_mut() {
        let content_type = headers
            .iter()
            .find(|h| {
                let name = h["name"].as_str().unwrap_or_default();
                name.eq_ignore_ascii_case("content-type")
            })
            .and_then(|h| h["value"].as_str())
            .unwrap_or_default();
        let scripts = inline_scripts::policy(content_type, &body);
        headers.push(policy_header(&scripts));
    }
    // `fulfillRequest` takes base64 only.
    reply["body"] = json!(STANDARD.encode(body));
}

/// One browser, one tab, one page.
struct Session<F> {
    to: ChildStdin,
    from: BufReader<ChildStdout>,
    /// Bytes of a message not yet complete. Lives here, not in `next`, so a
    /// timed-out read loses nothing.
    partial: Vec<u8>,
    last_id: u64,
    tab: Option<String>,
    frame: String,
    proxy: Option<Proxy>,
    allow: F,
    /// The document now in the main frame, and how far it has loaded.
    loader: Option<String>,
    parsed_at: Option<Instant>,
    quiet: bool,
    /// Documents whose body was asked for, by the id of that request.
    documents: HashMap<u64, Value>,
    /// HTTP status by document. The status arrives before the document does.
    status: HashMap<String, u64>,
}

impl<F: AsyncFn(&str) -> bool> Session<F> {
    fn new(to: ChildStdin, from: ChildStdout, proxy: Option<Proxy>, allow: F) -> Self {
        Self {
            to,
            from: BufReader::new(from),
            partial: Vec::new(),
            last_id: 0,
            tab: None,
            frame: String::new(),
            proxy,
            allow,
            loader: None,
            parsed_at: None,
            quiet: false,
            documents: HashMap::new(),
            status: HashMap::new(),
        }
    }

    async fn send(&mut self, method: &str, params: Value) -> Result<u64, Stop> {
        self.last_id += 1;
        let mut msg = json!({"id": self.last_id, "method": method, "params": params});
        // These belong to the whole browser; the rest to the one tab.
        let browser_wide = ["Browser.", "Target.", "Fetch."];
        if let Some(tab) = &self.tab
            && !browser_wide.iter().any(|d| method.starts_with(d))
        {
            msg["sessionId"] = json!(tab);
        }
        let mut bytes = msg.to_string().into_bytes();
        bytes.push(0);
        self.to.write_all(&bytes).await?;
        self.to.flush().await?;
        Ok(self.last_id)
    }

    /// The next message, after reacting to it if it is an event.
    async fn next(&mut self) -> Result<Value, Stop> {
        loop {
            let chunk = self.from.fill_buf().await?;
            if chunk.is_empty() {
                return Err(Stop::Closed);
            }
            let end = chunk.iter().position(|b| *b == 0);
            let take = end.unwrap_or(chunk.len());
            self.partial.extend_from_slice(&chunk[..take]);
            self.from.consume(end.map_or(take, |e| e + 1));
            if self.partial.len() > MAX_MESSAGE_BYTES {
                return Err(FetchError::TooLarge.into());
            }
            if end.is_some() {
                break;
            }
        }
        let msg: Value = serde_json::from_slice(&std::mem::take(&mut self.partial))
            .map_err(|e| fail(format!("Chromium sent an unreadable message: {e}")))?;
        self.react(&msg).await?;
        Ok(msg)
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, Stop> {
        let id = self.send(method, params).await?;
        loop {
            let mut msg = self.next().await?;
            if msg["id"] == id {
                if let Some(why) = msg["error"]["message"].as_str() {
                    return Err(fail(format!("Chromium refused {method}: {why}")).into());
                }
                return Ok(msg["result"].take());
            }
        }
    }

    async fn react(&mut self, msg: &Value) -> Result<(), Stop> {
        if let Some(mut reply) = msg["id"].as_u64().and_then(|id| self.documents.remove(&id)) {
            let body = &msg["result"];
            let bytes = match body["body"].as_str() {
                Some(raw) if body["base64Encoded"] == true => STANDARD
                    .decode(raw)
                    .map_err(|e| fail(format!("Chromium sent an unreadable page: {e}")))?,
                Some(text) => text.as_bytes().to_vec(),
                None => Vec::new(),
            };
            add_body(&mut reply, bytes);
            self.send("Fetch.fulfillRequest", reply).await?;
            return Ok(());
        }
        let p = &msg["params"];
        let main_frame = p["frameId"] == *self.frame;
        match msg["method"].as_str().unwrap_or_default() {
            // Paused a second time, now with the document's response. Chrome
            // ignores a policy header added to a response it streams itself, so
            // fetch the body and hand the whole document back.
            "Fetch.requestPaused" if p["responseStatusCode"].is_u64() => {
                let id = p["requestId"].clone();
                if is_redirect(p) {
                    // A redirect has no body; its target pauses again.
                    self.send("Fetch.continueRequest", json!({"requestId": id}))
                        .await?;
                } else {
                    let ask = self
                        .send("Fetch.getResponseBody", json!({"requestId": id}))
                        .await?;
                    self.documents.insert(ask, guarded_response(p));
                }
            }
            "Fetch.requestPaused" => {
                let id = &p["requestId"];
                let url = p["request"]["url"].as_str().unwrap_or_default();
                if (self.allow)(url).await {
                    self.send("Fetch.continueRequest", json!({"requestId": id}))
                        .await?;
                } else {
                    let refuse = json!({"requestId": id, "errorReason": "BlockedByClient"});
                    self.send("Fetch.failRequest", refuse).await?;
                }
            }
            "Fetch.authRequired" => {
                // Only the proxy gets credentials, never a site that asks.
                let answer = match &self.proxy {
                    Some(proxy) if p["authChallenge"]["source"] == "Proxy" => json!({
                        "response": "ProvideCredentials",
                        "username": proxy.username,
                        "password": proxy.password,
                    }),
                    _ => json!({"response": "CancelAuth"}),
                };
                let params = json!({"requestId": p["requestId"], "authChallengeResponse": answer});
                self.send("Fetch.continueWithAuth", params).await?;
            }
            // An open dialog blocks the page's scripts.
            "Page.javascriptDialogOpening" => {
                self.send("Page.handleJavaScriptDialog", json!({"accept": false}))
                    .await?;
            }
            "Network.responseReceived" if main_frame && p["type"] == "Document" => {
                if let (Some(loader), Some(status)) =
                    (p["loaderId"].as_str(), p["response"]["status"].as_u64())
                {
                    self.status.insert(loader.to_string(), status);
                }
            }
            // Also how a scripted redirect shows up: start over with that page.
            "Page.frameNavigated" if p["frame"]["id"] == *self.frame => {
                self.loader = p["frame"]["loaderId"].as_str().map(String::from);
                self.parsed_at = None;
                self.quiet = false;
            }
            "Page.lifecycleEvent" if main_frame && p["loaderId"].as_str() == self.loader() => {
                match p["name"].as_str() {
                    Some("DOMContentLoaded") => self.parsed_at = Some(Instant::now()),
                    Some("networkIdle") => self.quiet = true,
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn loader(&self) -> Option<&str> {
        self.loader.as_deref()
    }

    async fn read_page(&mut self, url: &str) -> Result<Page, Stop> {
        let version = self.call("Browser.getVersion", json!({})).await?;
        let blank = json!({"url": "about:blank"});
        let target = self.call("Target.createTarget", blank).await?["targetId"].take();
        // A tab's main frame has the tab's own id.
        self.frame = target.as_str().unwrap_or_default().to_string();
        let attach = json!({"targetId": target, "flatten": true});
        let attached = self.call("Target.attachToTarget", attach).await?;
        self.tab = attached["sessionId"].as_str().map(String::from);

        // Sites that filter on the headless name answer 403 before any page
        // loads, so send what regular Chrome of this version sends.
        if let Some(agent) = version["userAgent"].as_str() {
            let agent = agent.replace("HeadlessChrome", "Chrome");
            self.call("Network.setUserAgentOverride", json!({"userAgent": agent}))
                .await?;
        }
        self.call("Page.enable", json!({})).await?;
        let first = json!({"source": REMOVE_WEBRTC});
        self.call("Page.addScriptToEvaluateOnNewDocument", first)
            .await?;
        self.call("Network.enable", json!({})).await?;
        self.call("Page.setLifecycleEventsEnabled", json!({"enabled": true}))
            .await?;
        let screen = json!({"handleAuthRequests": true, "patterns": [
            {"requestStage": "Request"},
            {"requestStage": "Response", "resourceType": "Document"},
        ]});
        self.call("Fetch.enable", screen).await?;

        let nav = self.call("Page.navigate", json!({"url": url})).await?;
        if let Some(why) = nav["errorText"].as_str().filter(|w| !w.is_empty()) {
            return Err(fail(format!("Chromium could not open the page: {why}")).into());
        }
        while !self.quiet {
            let Some(parsed) = self.parsed_at else {
                self.next().await?;
                continue;
            };
            match tokio::time::timeout_at(parsed + SETTLE, self.next()).await {
                Ok(msg) => msg?,
                Err(_) => break,
            };
        }

        let status = self.loader().and_then(|l| self.status.get(l)).copied();
        if let Some(status) = status.filter(|s| *s >= 400) {
            return Err(fail(format!("the site answered Chrome with HTTP {status}")).into());
        }
        let read = json!({"expression": READ_PAGE, "returnByValue": true});
        let page = self.call("Runtime.evaluate", read).await?["result"]["value"].take();
        let Some(text) = page["text"].as_str() else {
            return Err(fail("Chromium returned no page text").into());
        };
        if text.len() > MAX_BODY_BYTES {
            return Err(FetchError::TooLarge.into());
        }
        let title = page["title"].as_str().filter(|t| !t.is_empty());
        Ok(Page {
            title: title.map(String::from),
            text: text.to_string(),
        })
    }
}

#[cfg(test)]
#[path = "chromium_tests.rs"]
mod tests;
