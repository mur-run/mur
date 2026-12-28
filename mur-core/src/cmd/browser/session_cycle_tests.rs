//! A browser session's state cycle across a hot reload (#2562, for #2543).
//!
//! `mcp_pool_reload.rs` proves the pool stops an idle old generation before
//! it starts the new one, with a mock server that never touches a profile.
//! `refresh_tests.rs` proves the watermark guard on `refresh_profile` alone.
//! What neither covers is the seam between them: the real `record` cycle —
//! `live_state::prepare` (load + watermark) → the proxy's session-end export
//! → `writeback::write_back` — run twice, one generation after the other, on
//! the same profile. That is what this file drives.
//!
//! The only stand-ins are the two things CI cannot have: `@playwright/mcp`
//! (an in-process fake that answers the export call by writing
//! `fixtures/storage_state.json`, in Playwright's `storageState` shape) and
//! the Keychain (an in-memory [`StateKeyStore`]). The proxy, the export
//! call, the profile lock, the encryption and the write-back are the
//! production code. A real-browser counterpart, which also pins this
//! fixture to what Playwright really exports, is opt-in (`MUR_BROWSER_E2E`)
//! beside `mur-core/tests/it/browser_live_f1.rs`.

use super::*;
use crate::cmd::browser::live_state;
use anyhow::Result;
use mur_browser::abandon::{self, Reason};
use mur_browser::auth::{ProfileMeta, write_meta};
use mur_browser::proxy::{ForwardHook, run_io_exporting};
use mur_browser::state::{StateKeyStore, read_state, write_state};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const SITE: &str = "gitea";
const HOST: &str = "app.example.com";
const FIXTURE: &str = include_str!("fixtures/storage_state.json");
/// The proxy's internal channels hold whole lines; any size above one
/// storage-state message works.
const PIPE_BYTES: usize = 64 * 1024;

#[derive(Default)]
struct MemoryStore(Mutex<std::collections::HashMap<String, String>>);
impl StateKeyStore for MemoryStore {
    fn get(&self, account: &str) -> Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(account).cloned())
    }
    fn set(&self, account: &str, value: &str) -> Result<()> {
        self.0.lock().unwrap().insert(account.into(), value.into());
        Ok(())
    }
}

/// The fixture with `token` as the login cookie and token, expiring well
/// past the write-back's minimum session lifetime.
fn storage_state(token: &str) -> String {
    let expires = (chrono::Utc::now() + chrono::Duration::days(30)).timestamp();
    FIXTURE
        .replace("{{TOKEN}}", token)
        .replace("{{EXPIRES}}", &expires.to_string())
}

/// A saved profile, as `mur browser auth` leaves it, logged in as `token`.
fn saved_profile(home: &Path, token: &str, store: &MemoryStore) {
    std::fs::create_dir_all(paths::profile_dir(home, SITE)).unwrap();
    let state = storage_state(token);
    write_state(&paths::profile_state(home, SITE), state.as_bytes(), store).unwrap();
    let meta = ProfileMeta {
        url: format!("https://{HOST}/login"),
        last_auth: chrono::Utc::now() - chrono::Duration::days(1),
        earliest_cookie_expires: None,
        allow_domains: vec![HOST.into()],
        state_hosts: Vec::new(),
        last_refresh: None,
        writeback_abandoned: None,
    };
    write_meta(&paths::profile_meta(home, SITE), &meta).unwrap();
}

fn saved_token(home: &Path, store: &MemoryStore) -> String {
    let plain = read_state(&paths::profile_state(home, SITE), store).unwrap();
    token_of(&plain)
}

fn token_of(state: &[u8]) -> String {
    let v: Value = serde_json::from_slice(state).unwrap();
    v["cookies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "sid")
        .and_then(|c| c["value"].as_str())
        .unwrap()
        .to_owned()
}

/// What the browser was launched with: the `--storage-state` file.
fn injected_token(injected: &live_state::InjectedState) -> String {
    let arg = injected.arg();
    let path = arg.strip_prefix("--storage-state=").unwrap();
    token_of(&std::fs::read(path).unwrap())
}

/// The `path` the export snippet hands to `storageState`, which
/// `refresh::export_code` serialises as a JSON string literal.
fn export_target(code: &str) -> std::path::PathBuf {
    let rest = code.split_once("path: ").expect("export path in code").1;
    let path: String = serde_json::Deserializer::from_str(rest)
        .into_iter::<String>()
        .next()
        .expect("a string literal")
        .unwrap();
    path.into()
}

/// Stand-in for `@playwright/mcp`: answers every request, and answers the
/// session-end `browser_run_code_unsafe` export by writing the fixture
/// logged in as `token` where the snippet asks. Returns when the proxy
/// closes its stdin. `calls` collects the tool names it was asked for.
async fn fake_playwright(
    from_proxy: tokio::io::DuplexStream,
    mut to_proxy: tokio::io::DuplexStream,
    token: String,
    calls: Arc<Mutex<Vec<String>>>,
) {
    let mut lines = BufReader::new(from_proxy).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let req: Value = serde_json::from_str(&line).unwrap();
        let Some(id) = req.get("id").cloned() else {
            continue;
        };
        let result = match req["method"].as_str() {
            Some("tools/call") => {
                let tool = req["params"]["name"].as_str().unwrap_or_default();
                calls.lock().unwrap().push(tool.to_owned());
                if tool == "browser_run_code_unsafe" {
                    let code = req["params"]["arguments"]["code"].as_str().unwrap();
                    std::fs::write(export_target(code), storage_state(&token)).unwrap();
                }
                json!({ "content": [{ "type": "text", "text": "storage state saved" }] })
            }
            _ => json!({}),
        };
        let resp = json!({ "jsonrpc": "2.0", "id": id, "result": result });
        to_proxy
            .write_all(format!("{resp}\n").as_bytes())
            .await
            .unwrap();
    }
}

/// One browser generation's whole life, as `record` runs it: load the
/// profile, run the real proxy against a fake server whose browser is now
/// logged in as `ends_as`, hang up as the agent does on a reload, and write
/// the export back. Returns the token the browser was launched with.
async fn generation(home: &Path, store: &MemoryStore, ends_as: &str) -> String {
    let profiles = [SITE.to_owned()];
    let mut injected = live_state::prepare(home, &profiles, store)
        .unwrap()
        .expect("a bound profile is injected");
    let launched_with = injected_token(&injected);
    finish(home, store, Some(&mut injected), ends_as).await;
    launched_with
}

/// The session half of [`generation`], for tests that interleave two.
async fn finish(
    home: &Path,
    store: &MemoryStore,
    injected: Option<&mut live_state::InjectedState>,
    ends_as: &str,
) {
    let profiles = [SITE.to_owned()];
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (proxy_in, fake_in) = tokio::io::duplex(PIPE_BYTES);
    let (fake_out, proxy_out) = tokio::io::duplex(PIPE_BYTES);
    let fake = tokio::spawn(fake_playwright(
        fake_in,
        fake_out,
        ends_as.to_owned(),
        calls.clone(),
    ));
    // The agent side is already closed: a reload retires the generation by
    // hanging up while its browser is still running, which is exactly when
    // the proxy asks for the export.
    let (agent_in, agent_hangs_up) = tokio::io::duplex(PIPE_BYTES);
    drop(agent_hangs_up);
    around_session(
        home,
        &profiles,
        injected,
        store,
        ForwardHook,
        |hook, export| async move {
            run_io_exporting(
                agent_in,
                tokio::io::sink(),
                proxy_in,
                proxy_out,
                hook,
                export.as_deref(),
            )
            .await
        },
    )
    .await
    .unwrap();
    fake.await.unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        ["browser_run_code_unsafe"],
        "the proxy asks the live browser for its state once, on hang-up"
    );
}

/// #2562: the ordering #2553 enforces — old generation fully gone before the
/// new one loads — must carry the refreshed login across. The new
/// generation starts from the old one's write-back, not the copy before it,
/// and its own write-back is not mistaken for a profile changed elsewhere.
#[tokio::test]
async fn a_hot_reload_carries_the_refreshed_login_to_the_next_generation() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let store = MemoryStore::default();
    saved_profile(home, "boot", &store);

    let first = generation(home, &store, "rotated-by-gen1").await;
    assert_eq!(first, "boot");
    assert_eq!(saved_token(home, &store), "rotated-by-gen1");

    let second = generation(home, &store, "rotated-by-gen2").await;
    assert_eq!(
        second, "rotated-by-gen1",
        "the new generation must start from the old one's write-back"
    );
    assert_eq!(
        saved_token(home, &store),
        "rotated-by-gen2",
        "the new generation's own write-back must be saved"
    );
    assert_eq!(
        abandon::pending(home, SITE).unwrap(),
        None,
        "no 'changed elsewhere' notice: nothing else touched the profile"
    );
}

/// The negative control, and #2543 as it was: the new generation loaded
/// before the old one wrote back. This pins that the test above can see the
/// bug — the same cycle, overlapped, loses the new generation's login and
/// records the misleading "newer copy" notice.
#[tokio::test]
async fn an_overlapping_reload_loses_the_new_generations_login() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let store = MemoryStore::default();
    saved_profile(home, "boot", &store);
    let profiles = [SITE.to_owned()];

    let mut old = live_state::prepare(home, &profiles, &store)
        .unwrap()
        .unwrap();
    // The new generation starts while the old one is still running.
    let mut new = live_state::prepare(home, &profiles, &store)
        .unwrap()
        .unwrap();
    assert_eq!(injected_token(&new), "boot", "it loaded the stale copy");

    finish(home, &store, Some(&mut old), "rotated-by-gen1").await;
    finish(home, &store, Some(&mut new), "rotated-by-gen2").await;

    assert_eq!(
        saved_token(home, &store),
        "rotated-by-gen1",
        "the new generation's write-back is refused"
    );
    let notice = abandon::pending(home, SITE).unwrap().expect("a notice");
    assert_eq!(notice.reason, Reason::NewerCopy);
}
