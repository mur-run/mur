//! #2562 end to end: a real hot reload of a real browser MCP entry carries
//! the refreshed login to the next generation (#2543).
//!
//! Opt-in: set `MUR_BROWSER_E2E=1`, like `browser_live_f1.rs`. It needs the
//! pinned `@playwright/mcp` and Chromium from `mur browser setup`, `node`,
//! and the Keychain's browser state key (`browser/state-key`): the `mur`
//! child encrypts with it, so the test seeds the profile with it too. macOS
//! may ask once to let the test binary read that item.
//!
//! What runs: the agent runtime's own `McpPool`, hot-reloading an entry that
//! launches the real `mur browser record --profile <site>` child, and a
//! loopback HTTP site that logs a browser in by setting its `sid` cookie.
//! Generation 1 logs in as `gen1`; editing the entry retires it (stdin EOF →
//! session-end export → write-back) before generation 2 starts. Generation 2
//! must send `sid=gen1` and its own write-back (`gen2`) must be saved, with
//! no "changed elsewhere" notice.
//!
//! It also pins the CI test's fake to reality: the state Playwright really
//! exported must carry every field `src/cmd/browser/fixtures/storage_state.json`
//! uses, so `session_cycle_tests` cannot drift from what the browser writes.
#![cfg(unix)]

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mur_agent_runtime::mcp::pool::McpPool;
use mur_agent_runtime::sandbox::SandboxPolicy;
use mur_browser::auth::{ProfileMeta, write_meta};
use mur_browser::paths;
use mur_browser::state::{KeychainStateKeyStore, read_state, write_state};
use mur_common::agent::McpServerEntry;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const GATE: &str = "MUR_BROWSER_E2E";
const SITE: &str = "reload";
const SERVER: &str = "browser";
const HOST: &str = "127.0.0.1";
/// Per tool call: the first one launches Chromium.
const CALL_TIMEOUT_SECS: u32 = 90;
const RUN_DEADLINE: Duration = Duration::from_secs(300);
/// Cookie lifetime well past the write-back's minimum session lifetime.
const COOKIE_MAX_AGE_SECS: i64 = 30 * 24 * 3600;
const FIXTURE: &str = include_str!("../../src/cmd/browser/fixtures/storage_state.json");

fn gated() -> bool {
    if std::env::var_os(GATE).is_some_and(|v| !v.is_empty() && v != "0") {
        return true;
    }
    eprintln!("skipped: set {GATE}=1 to run the browser hot-reload write-back e2e");
    false
}

/// Loopback site. `/login?t=X` sets `sid=X`; every request's `Cookie`
/// header is recorded by path, so the test sees what the browser sent.
struct Site {
    port: u16,
    seen: Arc<Mutex<Vec<(String, String)>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Site {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind((HOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let log = log.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let mut len = 0;
                    while !buf[..len].windows(4).any(|w| w == b"\r\n\r\n") && len < buf.len() {
                        match sock.read(&mut buf[len..]).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => len += n,
                        }
                    }
                    let head = String::from_utf8_lossy(&buf[..len]).into_owned();
                    let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let cookie = head
                        .lines()
                        .find_map(|l| l.strip_prefix("Cookie: ").or(l.strip_prefix("cookie: ")))
                        .unwrap_or("")
                        .to_owned();
                    log.lock().unwrap().push((path.clone(), cookie));
                    let set = path
                        .strip_prefix("/login?t=")
                        .map(|t| {
                            format!(
                                "Set-Cookie: sid={t}; Path=/; Max-Age={COOKIE_MAX_AGE_SECS}\r\n"
                            )
                        })
                        .unwrap_or_default();
                    let body = "<html><body>ok</body></html>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\n{set}Content-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        Self { port, seen, task }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{HOST}:{}{path}", self.port)
    }

    fn cookie_sent_to(&self, path: &str) -> Option<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(p, _)| p == path)
            .map(|(_, c)| c.clone())
    }
}

/// The temp home needs the pinned server; link the one `mur browser setup`
/// installed rather than running npm here (as `browser_live_f1.rs` does).
fn seed_server_install(mur_home: &Path) {
    let system_home = paths::system_mur_home().expect("locate the MUR home");
    let src = mur_browser::server::install_dir(&system_home);
    assert!(
        mur_browser::server::installed_entry(&src).is_some(),
        "{}",
        mur_browser::server::missing_install_error(&src)
    );
    let dst = mur_browser::server::install_dir(mur_home);
    std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&src, &dst).expect("link the installed server");
}

/// A profile as `mur browser auth` leaves it, logged in as `boot`.
fn seed_profile(mur_home: &Path, site: &Site) {
    std::fs::create_dir_all(paths::profile_dir(mur_home, SITE)).unwrap();
    let expires = (chrono::Utc::now() + chrono::Duration::seconds(COOKIE_MAX_AGE_SECS)).timestamp();
    let state = json!({
        "cookies": [{
            "name": "sid", "value": "boot", "domain": HOST, "path": "/",
            "expires": expires, "httpOnly": false, "secure": false, "sameSite": "Lax"
        }],
        "origins": []
    });
    write_state(
        &paths::profile_state(mur_home, SITE),
        state.to_string().as_bytes(),
        &KeychainStateKeyStore,
    )
    .expect("encrypt the seed profile with the Keychain state key");
    let meta = ProfileMeta {
        url: site.url("/login"),
        last_auth: chrono::Utc::now() - chrono::Duration::days(1),
        earliest_cookie_expires: None,
        allow_domains: vec![HOST.into()],
        state_hosts: Vec::new(),
        last_refresh: None,
        writeback_abandoned: None,
    };
    write_meta(&paths::profile_meta(mur_home, SITE), &meta).unwrap();
}

/// The entry as `mur browser bind` would write it; `run` differs per
/// generation, which is the edit that makes the pool hot-reload it.
fn entry(run: &str) -> McpServerEntry {
    McpServerEntry {
        name: SERVER.into(),
        command: env!("CARGO_BIN_EXE_mur").into(),
        args: [
            "browser",
            "record",
            "--run",
            run,
            "--mode",
            "automation",
            "--profile",
            SITE,
            "--",
            "--headless",
        ]
        .iter()
        .map(|a| (*a).to_owned())
        .collect(),
        timeout_secs: Some(CALL_TIMEOUT_SECS),
        ..Default::default()
    }
}

fn saved(mur_home: &Path) -> Value {
    let plain = read_state(
        &paths::profile_state(mur_home, SITE),
        &KeychainStateKeyStore,
    )
    .unwrap();
    serde_json::from_slice(&plain).unwrap()
}

fn sid(state: &Value) -> Option<String> {
    state["cookies"]
        .as_array()?
        .iter()
        .find(|c| c["name"] == "sid")?["value"]
        .as_str()
        .map(ToOwned::to_owned)
}

fn keys(v: &Value) -> BTreeSet<String> {
    v.as_object()
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default()
}

/// Every field the CI fixture relies on is in what Playwright really wrote.
fn assert_fixture_matches(real: &Value) {
    let fixture: Value = serde_json::from_str(
        &FIXTURE
            .replace("\"{{TOKEN}}\"", "\"t\"")
            .replace("{{TOKEN}}", "t")
            .replace("{{EXPIRES}}", "0"),
    )
    .unwrap();
    assert!(keys(&fixture).is_subset(&keys(real)), "top level: {real}");
    let fixture_cookie = keys(&fixture["cookies"][0]);
    for cookie in real["cookies"].as_array().unwrap() {
        assert!(
            fixture_cookie.is_subset(&keys(cookie)),
            "Playwright cookie lacks a field the fixture uses: {cookie}"
        );
    }
}

async fn navigate(pool: &McpPool, url: &str) {
    let client = pool.client(SERVER).await.expect("browser generation");
    let resp = client
        .lock()
        .await
        .call_tool("browser_navigate", json!({ "url": url }))
        .await
        .expect("browser_navigate");
    assert_ne!(resp["isError"], json!(true), "navigate {url}: {resp}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_hot_reload_carries_the_refreshed_login_to_the_next_generation() {
    if !gated() {
        return;
    }
    tokio::time::timeout(RUN_DEADLINE, run())
        .await
        .expect("hot-reload e2e exceeded its whole-run deadline");
}

async fn run() {
    let home = tempfile::tempdir().unwrap();
    let mur_home = home.path();
    // Before `MUR_HOME` moves: the installed server is found through it.
    seed_server_install(mur_home);
    let _env = mur_common::test_env::EnvGuard::set([("MUR_HOME", mur_home)]);
    let site = Site::start().await;
    seed_profile(mur_home, &site);

    let served = Arc::new(Mutex::new(entry("reload-gen1")));
    let pool = McpPool::new(
        vec![entry("reload-gen1")],
        SandboxPolicy::default(),
        None,
        None,
    );
    let source = served.clone();
    pool.attach_live(Box::new(move |name| {
        let e = source.lock().unwrap().clone();
        (e.name == name).then_some(e)
    }));

    // Generation 1 starts from the saved login and the site rotates it.
    navigate(&pool, &site.url("/before")).await;
    assert_eq!(site.cookie_sent_to("/before").as_deref(), Some("sid=boot"));
    navigate(&pool, &site.url("/login?t=gen1")).await;

    // The edit: the next call retires generation 1 (its write-back runs as
    // it exits) before generation 2 loads the profile.
    *served.lock().unwrap() = entry("reload-gen2");
    navigate(&pool, &site.url("/after-reload")).await;
    let after_gen1 = saved(mur_home);
    assert_eq!(
        sid(&after_gen1).as_deref(),
        Some("gen1"),
        "generation 1's write-back"
    );
    assert_fixture_matches(&after_gen1);
    assert_eq!(
        site.cookie_sent_to("/after-reload").as_deref(),
        Some("sid=gen1"),
        "generation 2 must start from generation 1's write-back"
    );

    navigate(&pool, &site.url("/login?t=gen2")).await;
    pool.shutdown().await;
    assert_eq!(
        sid(&saved(mur_home)).as_deref(),
        Some("gen2"),
        "generation 2's write-back must be saved, not refused as a newer copy"
    );
    assert_eq!(
        mur_browser::abandon::pending(mur_home, SITE).unwrap(),
        None,
        "no 'changed elsewhere' notice"
    );
    site.task.abort();
}
