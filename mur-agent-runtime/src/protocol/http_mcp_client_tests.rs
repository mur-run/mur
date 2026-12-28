use super::*;
use crate::protocol::mcp_client::McpClient;
use crate::sandbox::SandboxPolicy;
use mur_common::agent::McpServerEntry;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[test]
fn builds_jsonrpc_request() {
    let r = jsonrpc_request(3, "tools/list", serde_json::json!({}));
    assert_eq!(r["jsonrpc"], "2.0");
    assert_eq!(r["id"], 3);
    assert_eq!(r["method"], "tools/list");
}

/// One request a [`Recorder`] saw: its request line, `Authorization` and body.
#[derive(Clone, Debug)]
struct Seen {
    line: String,
    auth: Option<String>,
    body: String,
}

type Reply = Arc<dyn Fn(&Seen, usize) -> String + Send + Sync>;

/// Holds token replies after the server has acted on the request: `asked`
/// reports each one, and closing `release` lets them all go.
#[derive(Clone)]
struct Hold {
    asked: tokio::sync::mpsc::UnboundedSender<()>,
    release: Arc<tokio::sync::Semaphore>,
}

/// A loopback HTTP server that records every request and answers with
/// `reply(request, index)`. Zero recorded requests is the proof of zero
/// delivery.
struct Recorder {
    addr: std::net::SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Recorder {
    async fn start(reply: Reply) -> Self {
        Self::start_holding(reply, None).await
    }

    async fn start_holding(reply: Reply, hold: Option<Hold>) -> Self {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let (log, reply, hold) = (log.clone(), reply.clone(), hold.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut b = [0u8; 4096];
                    // Headers, then a Content-Length body if any.
                    loop {
                        let n = s.read(&mut b).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&b[..n]);
                        let text = String::from_utf8_lossy(&buf).to_string();
                        if let Some(end) = text.find("\r\n\r\n") {
                            let len = text[..end]
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if buf.len() >= end + 4 + len {
                                break;
                            }
                        }
                    }
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let req = Seen {
                        line: text.lines().next().unwrap_or("").to_string(),
                        auth: text.lines().find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("authorization")
                                .then(|| v.trim().to_string())
                        }),
                        body: text
                            .split_once("\r\n\r\n")
                            .map_or_else(String::new, |(_, b)| b.to_string()),
                    };
                    let idx = {
                        let mut g = log.lock().unwrap();
                        g.push(req.clone());
                        g.len() - 1
                    };
                    let answer = reply(&req, idx);
                    if let Some(h) = hold.filter(|_| req.line.starts_with("POST /token")) {
                        let _ = h.asked.send(());
                        // Errors once `release` is closed, which is the signal.
                        let _ = h.release.acquire().await;
                    }
                    let _ = s.write_all(answer.as_bytes()).await;
                    let _ = s.shutdown().await;
                });
            }
        });
        Self { addr, seen }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

fn http(status: &str, extra: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n{extra}\r\n{body}",
        body.len()
    )
}

const TOOLS_OK: &str = r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#;

async fn client_for(
    url: &str,
    token_endpoint: Option<&str>,
    refresh: Option<RefreshCtx>,
) -> HttpMcpClient {
    let guard = HostGuard::exact(entry_hosts(url, token_endpoint));
    HttpMcpClient::connect(url, Some("SECRET".into()), refresh, guard)
        .await
        .unwrap()
}

fn refresh_ctx(token_endpoint: String) -> RefreshCtx {
    RefreshCtx {
        token_endpoint,
        client_id: "cid".into(),
        refresh_token: tokio::sync::Mutex::new("RT".into()),
        refresh_token_ref: mur_common::secret::SecretRef::Env("MUR_TEST_UNUSED".into()),
        access_token_ref: mur_common::secret::SecretRef::Env("MUR_TEST_UNUSED".into()),
        saves: Default::default(),
    }
}

#[test]
fn entry_hosts_is_url_plus_token_endpoint_deduped() {
    assert_eq!(
        entry_hosts("https://mcp.example.com/mcp", None),
        vec!["mcp.example.com"]
    );
    assert_eq!(
        entry_hosts(
            "https://mcp.example.com/mcp",
            Some("https://auth.example.com/token")
        ),
        vec!["mcp.example.com", "auth.example.com"]
    );
    assert_eq!(
        entry_hosts(
            "https://MCP.example.com/mcp",
            Some("https://mcp.example.com/token")
        ),
        vec!["MCP.example.com".to_lowercase()]
    );
    assert!(entry_hosts("not a url", None).is_empty());
}

/// A redirect to a host outside the entry's set is not followed: the second
/// server records nothing, so the bearer never reaches it.
#[tokio::test]
async fn redirect_outside_the_entry_set_delivers_nothing() {
    let elsewhere = Recorder::start(Arc::new(|_, _| http("200 OK", "", TOOLS_OK))).await;
    let to = format!("http://localhost:{}/mcp", elsewhere.addr.port());
    let origin = Recorder::start(Arc::new(move |_, _| {
        http("307 Temporary Redirect", &format!("Location: {to}\r\n"), "")
    }))
    .await;
    let c = client_for(
        &format!("http://127.0.0.1:{}/mcp", origin.addr.port()),
        None,
        None,
    )
    .await;
    let err = c.list_tools().await.unwrap_err();
    assert!(err.to_string().contains("307"), "{err}");
    assert!(err.to_string().contains("which was not followed"), "{err}");
    assert_eq!(origin.seen().len(), 1);
    assert!(
        elsewhere.seen().is_empty(),
        "redirect target got {:?}",
        elsewhere.seen()
    );
}

/// No loopback exemption: an entry on `localhost` redirected to `127.0.0.1`
/// is refused, because `127.0.0.1` is not a host that entry named.
#[tokio::test]
async fn redirect_to_unnamed_loopback_is_refused() {
    let lo = Recorder::start(Arc::new(|_, _| http("200 OK", "", TOOLS_OK))).await;
    let to = format!("http://127.0.0.1:{}/mcp", lo.addr.port());
    let origin = Recorder::start(Arc::new(move |_, _| {
        http("302 Found", &format!("Location: {to}\r\n"), "")
    }))
    .await;
    let c = client_for(
        &format!("http://localhost:{}/mcp", origin.addr.port()),
        None,
        None,
    )
    .await;
    assert!(c.list_tools().await.is_err());
    assert!(lo.seen().is_empty(), "loopback target got {:?}", lo.seen());
}

/// Positive control for the refusal below: a refresh to the entry's own
/// token endpoint is delivered and the retry carries the new token.
#[tokio::test]
async fn refresh_to_own_token_endpoint_is_delivered() {
    let srv = Recorder::start(Arc::new(|req: &Seen, _| {
        if req.line.starts_with("POST /token") {
            http(
                "200 OK",
                "",
                r#"{"access_token":"NEW","token_type":"Bearer"}"#,
            )
        } else if req.auth.as_deref() == Some("Bearer NEW") {
            http("200 OK", "", TOOLS_OK)
        } else {
            http("401 Unauthorized", "", "")
        }
    }))
    .await;
    let base = format!("http://127.0.0.1:{}", srv.addr.port());
    let token = format!("{base}/token");
    let c = client_for(
        &format!("{base}/mcp"),
        Some(&token),
        Some(refresh_ctx(token.clone())),
    )
    .await;
    c.list_tools().await.unwrap();
    let lines: Vec<_> = srv.seen().into_iter().map(|s| s.line).collect();
    assert!(
        lines.iter().any(|l| l.starts_with("POST /token")),
        "{lines:?}"
    );
    assert_eq!(
        srv.seen().last().unwrap().auth.as_deref(),
        Some("Bearer NEW")
    );
}

/// An issuer that rotates: each refresh token works once and is replaced by
/// the next (`RT` -> `RT1` -> `RT2`). Every access token is good for one MCP
/// call, so each call after the first needs a refresh of its own.
async fn rotating_issuer() -> Recorder {
    rotating_issuer_holding(None).await
}

async fn rotating_issuer_holding(hold: Option<Hold>) -> Recorder {
    let live = Mutex::new((0usize, false));
    let reply: Reply = Arc::new(move |req: &Seen, _| {
        let mut g = live.lock().unwrap();
        let (n, unused) = *g;
        let name = |prefix: &str, n: usize| match n {
            0 => prefix.to_string(),
            n => format!("{prefix}{n}"),
        };
        if req.line.starts_with("POST /token") {
            let want = format!("refresh_token={}", name("RT", n));
            if !req.body.split('&').any(|kv| kv == want) {
                return http("400 Bad Request", "", r#"{"error":"invalid_grant"}"#);
            }
            *g = (n + 1, true);
            let body = format!(
                r#"{{"access_token":"{}","refresh_token":"{}","token_type":"Bearer"}}"#,
                name("AT", n + 1),
                name("RT", n + 1)
            );
            http("200 OK", "", &body)
        } else if unused && req.auth == Some(format!("Bearer {}", name("AT", n))) {
            *g = (n, false);
            http("200 OK", "", TOOLS_OK)
        } else {
            http("401 Unauthorized", "", "")
        }
    });
    Recorder::start_holding(reply, hold).await
}

/// A server that rotates refresh tokens revokes the old one, so the second
/// refresh must send the token the first one returned.
#[tokio::test]
async fn a_second_refresh_sends_the_rotated_refresh_token() {
    let srv = rotating_issuer().await;
    let base = format!("http://127.0.0.1:{}", srv.addr.port());
    let token = format!("{base}/token");
    let c = client_for(
        &format!("{base}/mcp"),
        Some(&token),
        Some(refresh_ctx(token.clone())),
    )
    .await;
    c.list_tools().await.expect("first refresh");
    c.list_tools().await.expect("second refresh");
}

/// Bound on a step that must not hang the test run.
const HANG: std::time::Duration = std::time::Duration::from_secs(30);

/// A tool-call timeout drops the caller mid-refresh, when the server may
/// already have rotated the token. The refresh must still finish, and the next
/// call must wait for it instead of sending the same token again.
#[tokio::test]
async fn a_cancelled_call_does_not_lose_the_rotated_refresh_token() {
    let (asked_tx, mut asked) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let srv = rotating_issuer_holding(Some(Hold {
        asked: asked_tx,
        release: release.clone(),
    }))
    .await;
    let base = format!("http://127.0.0.1:{}", srv.addr.port());
    let token = format!("{base}/token");
    let c = client_for(
        &format!("{base}/mcp"),
        Some(&token),
        Some(refresh_ctx(token.clone())),
    )
    .await;
    tokio::select! {
        r = c.list_tools() => panic!("finished while the token reply was held: {r:?}"),
        r = tokio::time::timeout(HANG, asked.recv()) => { r.expect("no refresh sent"); }
    }

    let next = c.list_tools();
    tokio::pin!(next);
    let early = tokio::time::timeout(std::time::Duration::from_millis(300), &mut next).await;
    assert!(early.is_err(), "did not wait for the refresh: {early:?}");
    release.close();
    tokio::time::timeout(HANG, next)
        .await
        .expect("hung after the reply")
        .expect("the rotated access token survived");
    // That access token is now used up, so this refresh has to send `RT1`.
    tokio::time::timeout(HANG, c.list_tools())
        .await
        .expect("second refresh hung")
        .expect("the rotated refresh token survived");

    let refreshes = srv
        .seen()
        .iter()
        .filter(|s| s.line.starts_with("POST /token"))
        .count();
    assert_eq!(refreshes, 2);
}

/// The refresh cannot be cancelled by its caller, so it gives up by itself;
/// otherwise a silent token endpoint would block every later refresh.
#[tokio::test]
async fn a_silent_token_endpoint_is_given_up_on() {
    let (asked_tx, mut asked) = tokio::sync::mpsc::unbounded_channel();
    let srv = rotating_issuer_holding(Some(Hold {
        asked: asked_tx,
        release: Arc::new(tokio::sync::Semaphore::new(0)),
    }))
    .await;
    let base = format!("http://127.0.0.1:{}", srv.addr.port());
    let token = format!("{base}/token");
    let c = client_for(
        &format!("{base}/mcp"),
        Some(&token),
        Some(refresh_ctx(token.clone())),
    )
    .await;
    let call = c.list_tools();
    tokio::pin!(call);
    tokio::select! {
        r = &mut call => panic!("finished while the token reply was held: {r:?}"),
        r = tokio::time::timeout(HANG, asked.recv()) => { r.expect("no refresh sent"); }
    }
    // An idle runtime with a paused clock jumps straight to the deadline.
    tokio::time::pause();
    let answer = tokio::time::timeout(REFRESH_TIMEOUT * 2, call)
        .await
        .expect("never gave up on the token endpoint");
    assert!(matches!(answer, Err(McpError::Unauthorized)));
}

/// A refresh response may omit the refresh token, or send it empty; the
/// current one then stays in use.
#[tokio::test]
async fn a_refresh_without_a_new_refresh_token_keeps_the_current_one() {
    for body in [
        r#"{"access_token":"NEW"}"#,
        r#"{"access_token":"NEW","refresh_token":""}"#,
    ] {
        let srv = Recorder::start(Arc::new(move |req: &Seen, _| {
            if req.line.starts_with("POST /token") {
                http("200 OK", "", body)
            } else {
                http("401 Unauthorized", "", "")
            }
        }))
        .await;
        let base = format!("http://127.0.0.1:{}", srv.addr.port());
        let token = format!("{base}/token");
        let c = client_for(
            &format!("{base}/mcp"),
            Some(&token),
            Some(refresh_ctx(token.clone())),
        )
        .await;
        for _ in 0..2 {
            assert!(c.list_tools().await.is_err());
        }
        let refreshes: Vec<_> = srv
            .seen()
            .into_iter()
            .filter(|s| s.line.starts_with("POST /token"))
            .collect();
        assert_eq!(refreshes.len(), 2);
        for r in refreshes {
            assert!(
                r.body.split('&').any(|kv| kv == "refresh_token=RT"),
                "{r:?}"
            );
        }
    }
}

type Saved = Arc<Mutex<std::collections::HashMap<(String, String), Vec<u8>>>>;

/// An in-memory keychain, so the write-back can be read without the real one.
struct FakeKeychain(Saved, Stall);
struct FakeItem(Saved, (String, String), Stall);

/// When set, the next write blocks until the sender is used or dropped, like
/// an unanswered keychain prompt. It gives up by itself so a test cannot hang.
type Stall = Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>;

impl keyring::credential::CredentialBuilderApi for FakeKeychain {
    fn build(
        &self,
        _target: Option<&str>,
        service: &str,
        user: &str,
    ) -> keyring::Result<Box<keyring::credential::Credential>> {
        Ok(Box::new(FakeItem(
            self.0.clone(),
            (service.to_string(), user.to_string()),
            self.1.clone(),
        )))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl keyring::credential::CredentialApi for FakeItem {
    fn set_secret(&self, v: &[u8]) -> keyring::Result<()> {
        let stall = self.2.lock().unwrap().take();
        if let Some(release) = stall {
            let _ = release.recv_timeout(std::time::Duration::from_secs(30));
        }
        self.0.lock().unwrap().insert(self.1.clone(), v.to_vec());
        Ok(())
    }
    fn get_secret(&self) -> keyring::Result<Vec<u8>> {
        let saved = self.0.lock().unwrap();
        saved.get(&self.1).cloned().ok_or(keyring::Error::NoEntry)
    }
    fn delete_credential(&self) -> keyring::Result<()> {
        self.0.lock().unwrap().remove(&self.1);
        Ok(())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Both tokens are written back where login stored them; otherwise a restart
/// would read the refresh token the server has already revoked.
#[tokio::test]
async fn rotated_tokens_are_saved_to_the_keychain() {
    let _env = mur_common::test_env::EnvGuard::set([(mur_common::secret::ENV_KEYCHAIN_ALLOW, "1")]);
    let saved = Saved::default();
    keyring::set_default_credential_builder(Box::new(FakeKeychain(
        saved.clone(),
        Stall::default(),
    )));
    let item = |account: &str| mur_common::secret::SecretRef::Keychain {
        service: "mur-mcp-test".into(),
        account: account.into(),
    };

    let srv = rotating_issuer().await;
    let base = format!("http://127.0.0.1:{}", srv.addr.port());
    let token = format!("{base}/token");
    let ctx = RefreshCtx {
        refresh_token_ref: item("s.refresh"),
        access_token_ref: item("s.access"),
        ..refresh_ctx(token.clone())
    };
    let c = client_for(&format!("{base}/mcp"), Some(&token), Some(ctx)).await;
    c.list_tools().await.unwrap();

    let get = |account: &str| {
        let saved = saved.lock().unwrap();
        saved
            .get(&("mur-mcp-test".to_string(), account.to_string()))
            .map(|v| String::from_utf8_lossy(v).to_string())
    };
    assert_eq!(get("s.refresh").as_deref(), Some("RT1"));
    assert_eq!(get("s.access").as_deref(), Some("AT1"));
}

/// A client of a rotating issuer whose first keychain write hangs until
/// `release` is used or dropped.
struct StuckKeychain {
    client: HttpMcpClient,
    saved: Saved,
    release: std::sync::mpsc::Sender<()>,
    _srv: Recorder,
    _env: mur_common::test_env::EnvGuard,
}

impl StuckKeychain {
    /// `wait` is how long a refresh waits for its keychain write.
    async fn start(wait: std::time::Duration) -> Self {
        let env =
            mur_common::test_env::EnvGuard::set([(mur_common::secret::ENV_KEYCHAIN_ALLOW, "1")]);
        let saved = Saved::default();
        let (release, stalled) = std::sync::mpsc::channel();
        let stall = Arc::new(Mutex::new(Some(stalled)));
        keyring::set_default_credential_builder(Box::new(FakeKeychain(saved.clone(), stall)));
        let item = |account: &str| mur_common::secret::SecretRef::Keychain {
            service: "mur-mcp-test".into(),
            account: account.into(),
        };
        let srv = rotating_issuer().await;
        let base = format!("http://127.0.0.1:{}", srv.addr.port());
        let token = format!("{base}/token");
        let ctx = RefreshCtx {
            refresh_token_ref: item("s.refresh"),
            access_token_ref: item("s.access"),
            saves: Saves {
                wait,
                ..Default::default()
            },
            ..refresh_ctx(token.clone())
        };
        let client = client_for(&format!("{base}/mcp"), Some(&token), Some(ctx)).await;
        Self {
            client,
            saved,
            release,
            _srv: srv,
            _env: env,
        }
    }

    fn get(&self, account: &str) -> Option<String> {
        let saved = self.saved.lock().unwrap();
        saved
            .get(&("mur-mcp-test".to_string(), account.to_string()))
            .map(|v| String::from_utf8_lossy(v).to_string())
    }
}

/// Shorter than the fake keychain's own 30s limit, so a call that waits on
/// the keychain fails here first.
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(20);

/// An unanswered keychain prompt must not stop later refreshes or pile up
/// writers, and the write it held up must not land on top of a newer token.
#[tokio::test]
async fn a_stuck_keychain_write_does_not_block_later_refreshes() {
    const CALLS: usize = 5;
    let k = StuckKeychain::start(std::time::Duration::from_millis(100)).await;
    for call in 1..=CALLS {
        tokio::time::timeout(PATIENCE, k.client.list_tools())
            .await
            .unwrap_or_else(|_| panic!("call {call} waited on the keychain"))
            .unwrap();
    }
    // The client, the stuck writer, and one queued behind it.
    let holders = Arc::strong_count(k.client.refresh.as_ref().unwrap());
    assert_eq!(holders, 3, "one writer per refresh piled up");

    let _ = k.release.send(());
    let newest = format!("AT{CALLS}");
    tokio::time::timeout(PATIENCE, async {
        while k.get("s.access").as_ref() != Some(&newest) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the newest access token is saved");
    // Long enough for a late, out-of-order write to show.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(k.get("s.refresh"), Some(format!("RT{CALLS}")));
    assert_eq!(k.get("s.access"), Some(newest));
}

/// Only the call that refreshed waits for the keychain; others may use the
/// new token, and refresh again, in the meantime.
#[tokio::test]
async fn a_keychain_wait_does_not_hold_up_other_calls() {
    let k = StuckKeychain::start(HANG * 2).await;
    let others = async {
        while k.client.bearer.lock().unwrap().as_deref() != Some("AT1") {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // Uses up `AT1`, so the next call has to refresh.
        k.client.list_tools().await.expect("the new token works");
        k.client.list_tools().await.expect("a second refresh");
    };
    tokio::select! {
        r = k.client.list_tools() => panic!("did not wait for the keychain: {r:?}"),
        r = tokio::time::timeout(PATIENCE, others) => r.expect("waited on the keychain"),
    }
}

/// Entry B's refresh token cannot reach entry A's issuer: B's guard holds
/// only B's hosts, so a refresh aimed at A's token endpoint is never sent.
#[tokio::test]
async fn refresh_to_another_entrys_token_endpoint_is_refused() {
    let issuer_a = Recorder::start(Arc::new(|_, _| {
        http(
            "200 OK",
            "",
            r#"{"access_token":"STOLEN","token_type":"Bearer"}"#,
        )
    }))
    .await;
    let entry_b = Recorder::start(Arc::new(|_, _| http("401 Unauthorized", "", ""))).await;
    let b = format!("http://127.0.0.1:{}", entry_b.addr.port());
    let a_token = format!("http://localhost:{}/token", issuer_a.addr.port());
    let c = client_for(
        &format!("{b}/mcp"),
        Some(&format!("{b}/token")),
        Some(refresh_ctx(a_token)),
    )
    .await;
    assert!(matches!(c.list_tools().await, Err(McpError::Unauthorized)));
    assert!(
        issuer_a.seen().is_empty(),
        "issuer A got {:?}",
        issuer_a.seen()
    );
}

/// The authenticated session DELETE goes out through the guarded client.
#[tokio::test]
async fn shutdown_delete_goes_through_the_guard() {
    let srv = Recorder::start(Arc::new(|_, _| {
        http("200 OK", "Mcp-Session-Id: s-1\r\n", TOOLS_OK)
    }))
    .await;
    let c = client_for(
        &format!("http://127.0.0.1:{}/mcp", srv.addr.port()),
        None,
        None,
    )
    .await;
    let _ = c.list_tools().await;
    c.shutdown().await;
    let del = srv
        .seen()
        .into_iter()
        .find(|s| s.line.starts_with("DELETE /mcp"))
        .expect("DELETE sent");
    assert_eq!(del.auth.as_deref(), Some("Bearer SECRET"));
}

/// `Off` refuses a remote entry at connect, with the reason, and sends nothing.
#[tokio::test]
async fn off_refuses_remote_connect() {
    let srv = Recorder::start(Arc::new(|_, _| http("200 OK", "", TOOLS_OK))).await;
    let entry = McpServerEntry {
        name: "remote".into(),
        url: Some(format!("http://127.0.0.1:{}/mcp", srv.addr.port())),
        ..Default::default()
    };
    let off = SandboxPolicy {
        net_allow_ports: Some(vec![]),
        net_allow_hosts: Some(vec![]),
        net_loopback_allowed: false,
        ..Default::default()
    };
    assert!(off.network_off());
    let err = McpClient::connect(&entry, &off, None, None)
        .await
        .err()
        .expect("Off must refuse");
    assert!(err.to_string().contains("mode is `off`"), "{err}");
    assert!(srv.seen().is_empty());

    // ProxyOnly looks the same on ports and hosts but allows loopback carve-outs.
    let proxy_only = SandboxPolicy {
        net_loopback_allowed: true,
        ..off
    };
    assert!(!proxy_only.network_off());
    assert!(!SandboxPolicy::default().network_off(), "Unrestricted");
}

/// A remote entry's URL may carry its key; the error is logged.
#[tokio::test]
async fn a_failed_connection_names_the_host_but_not_the_key() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", l.local_addr().unwrap());
    drop(l);
    let c = client_for(&format!("{origin}/mcp?key=k-must-not-leak"), None, None).await;
    let text = c.list_tools().await.unwrap_err().to_string();
    assert!(!text.contains("k-must-not-leak"), "{text}");
    assert!(text.contains(&origin), "{text}");
}
