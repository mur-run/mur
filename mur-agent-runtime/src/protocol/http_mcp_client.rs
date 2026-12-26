//! Streamable HTTP MCP transport.
//!
//! POSTs JSON-RPC 2.0 to a single endpoint and parses JSON-or-SSE responses,
//! per the MCP Streamable HTTP spec.  Bearer auth and `Mcp-Session-Id` session
//! tracking are both supported.
//!
// ponytail: reuse stdio client's existing JSON→type code — don't write second parser.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use super::mcp_client::{InitializeInfo, McpError, ToolInfo};
use super::mcp_sse::{jsonrpc_result_for, parse_sse_events};
use crate::sandbox::reqwest_guard::{GuardedHttpClient, HostGuard, error_with_origin};

const PROTOCOL_VERSION: &str = "2025-06-18";

/// How long a token endpoint has to answer a refresh. The refresh outlives a
/// cancelled caller, so nothing else would ever give up on it. It bounds only
/// that request (keychain writes have [`SAVE_WAIT`]), and a server that rotated
/// the token but never answered has still cost us the replacement.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a refresh waits for the keychain. A write can sit behind an
/// authorization prompt nobody answers; it then finishes, or not, on its own.
const SAVE_WAIT: Duration = Duration::from_secs(10);

/// Material needed to refresh an expired OAuth access token (RFC 6749 §6).
///
/// Carried by `HttpMcpClient` so that a 401 response can trigger one refresh
/// attempt and retry automatically.
pub struct RefreshCtx {
    pub token_endpoint: String,
    pub client_id: String,
    /// The resolved refresh token value (not a `SecretRef`: it is resolved at
    /// connect time). A refresh may return a replacement, and a server that
    /// rotates refuses the old one from then on (RFC 6749 §6), so this stays
    /// locked for a whole refresh: only one is ever in flight.
    pub refresh_token: tokio::sync::Mutex<String>,
    /// Where `refresh_token` came from; a replacement is persisted here.
    pub refresh_token_ref: mur_common::secret::SecretRef,
    /// The `SecretRef` for the access token; used to persist the refreshed
    /// token back to the keychain so subsequent process restarts pick it up.
    pub access_token_ref: mur_common::secret::SecretRef,
    /// State of the write-back to the keychain.
    pub saves: Saves,
}

/// What a [`RefreshCtx`] still has to write back. One write runs at a time and
/// takes the newest values, so a slow one cannot undo a later one.
pub struct Saves {
    /// The `(refresh, access)` tokens not yet handed to the keychain. Holding
    /// an access token means a writer that will take both is already queued.
    pending: Mutex<(Option<String>, Option<String>)>,
    writing: tokio::sync::Mutex<()>,
    /// How long a refresh waits for its write; [`SAVE_WAIT`] outside tests.
    wait: Duration,
    /// Set once the "replacement cannot be saved" warning has been logged.
    unsaved_warned: AtomicBool,
}

impl Default for Saves {
    fn default() -> Self {
        Self {
            pending: Default::default(),
            writing: Default::default(),
            wait: SAVE_WAIT,
            unsaved_warned: Default::default(),
        }
    }
}

impl RefreshCtx {
    /// Adopt the tokens a refresh returned: use a replacement refresh token
    /// from now on, and start persisting what changed so a restart reads live
    /// tokens. Returns the write if it is worth waiting for (see [`Self::save`]).
    fn adopt(
        self: &Arc<Self>,
        current: &mut String,
        tokens: &crate::oauth::Tokens,
    ) -> Option<tokio::task::JoinHandle<()>> {
        // A response without a refresh token means the current one stays valid.
        if let Some(new) = tokens.refresh_token.as_ref().filter(|t| !t.is_empty()) {
            // Only the keychain can be written back to.
            if new != current
                && !matches!(
                    self.refresh_token_ref,
                    mur_common::secret::SecretRef::Keychain { .. }
                )
                && !self.saves.unsaved_warned.swap(true, Ordering::Relaxed)
            {
                tracing::warn!(
                    "MCP server replaced the refresh token, but only a keychain: source can be updated; after a reconnect you may need a new login"
                );
            }
            current.clone_from(new);
            self.saves.pending.lock().unwrap().0 = Some(new.clone());
        }
        let access = Some(tokens.access_token.clone());
        let queued = std::mem::replace(&mut self.saves.pending.lock().unwrap().1, access);
        // A queued writer takes these values too. Starting another each time
        // would pile up tasks for as long as the keychain hangs.
        if queued.is_some() { None } else { self.save() }
    }

    /// Start writing what is pending. `None` if an earlier write is still
    /// running: it may be stuck, so do not wait behind it.
    fn save(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        let busy = self.saves.writing.try_lock().is_err();
        let ctx = self.clone();
        // Its own task: giving up on the wait must not let a second write start.
        let write = tokio::spawn(async move {
            let _one_at_a_time = ctx.saves.writing.lock().await;
            let (refresh, access) = std::mem::take(&mut *ctx.saves.pending.lock().unwrap());
            // Refresh first: it is the one a reconnect cannot do without.
            if let Some(t) = refresh {
                persist(&ctx.refresh_token_ref, &t, "refresh").await;
            }
            if let Some(t) = access {
                persist(&ctx.access_token_ref, &t, "access").await;
            }
        });
        (!busy).then_some(write)
    }

    /// Give `write` [`Saves::wait`] to finish, then leave it to itself.
    async fn wait_for(&self, write: tokio::task::JoinHandle<()>) {
        let wait = self.saves.wait;
        if tokio::time::timeout(wait, write).await.is_err() {
            tracing::warn!(
                "the keychain has not saved the refreshed MCP tokens after {wait:?}; if it never does, a reconnect may need a new login"
            );
        }
    }
}

/// Best-effort write back to the keychain (it may be locked or sandboxed off):
/// this connection already holds the token, so a failure only shows on the
/// next one (a restart or a config reload). Say so now. A failed write is not
/// retried; only a later refresh writes again. Never logs the value.
async fn persist(to: &mur_common::secret::SecretRef, value: &str, which: &str) {
    if let mur_common::secret::SecretRef::Keychain { service, account } = to
        && let Err(e) = mur_common::secret::keychain_set(service, account, value).await
    {
        tracing::warn!(
            "refreshed MCP {which} token was not saved, so a reconnect may need a new login: {e}"
        );
    }
}

/// Replace the access token after `rejected` drew a 401; `false` if it could
/// not be. Must run in its own task: once the server has rotated the refresh
/// token, dropping this before [`RefreshCtx::adopt`] loses the replacement.
async fn renew_bearer(
    http: GuardedHttpClient,
    ctx: Arc<RefreshCtx>,
    bearer: Arc<Mutex<Option<String>>>,
    rejected: Option<String>,
) -> bool {
    let mut refresh_token = ctx.refresh_token.lock().await;
    // Another call refreshed while this one waited.
    if *bearer.lock().unwrap() != rejected {
        return true;
    }
    let answer = tokio::time::timeout(
        REFRESH_TIMEOUT,
        crate::oauth::refresh(&http, &ctx.token_endpoint, &ctx.client_id, &refresh_token),
    )
    .await
    .unwrap_or_else(|_| {
        Err(anyhow::anyhow!(
            "no answer from the token endpoint within {}s",
            REFRESH_TIMEOUT.as_secs()
        ))
    });
    match answer {
        Ok(tokens) => {
            *bearer.lock().unwrap() = Some(tokens.access_token.clone());
            let write = ctx.adopt(&mut refresh_token, &tokens);
            // Other calls need only the new token, not the keychain.
            drop(refresh_token);
            if let Some(write) = write {
                ctx.wait_for(write).await;
            }
            true
        }
        Err(e) => {
            // The caller only learns "unauthorized", so say why here.
            // Outermost message only: a parse error further down could quote
            // the response.
            tracing::warn!("MCP token refresh failed: {e}");
            false
        }
    }
}

pub struct HttpMcpClient {
    /// The only HTTP capability this client has: every POST, the session
    /// DELETE, every redirect hop and the OAuth refresh are host-checked
    /// against this entry's own set (#D6).
    http: GuardedHttpClient,
    url: String,
    /// Mutable under `&self` so the refresh-on-401 path can swap in a new token.
    bearer: Arc<Mutex<Option<String>>>,
    session_id: Mutex<Option<String>>,
    next_id: AtomicI64,
    /// Refresh context; `None` when no OAuth refresh token is available.
    refresh: Option<Arc<RefreshCtx>>,
}

/// The hosts one remote entry may reach: its `url` host, plus its OAuth
/// `token_endpoint` host when it has one. Frozen on the client at connect, so
/// one entry's bearer or refresh token cannot reach another entry's server.
/// An unparsable URL contributes nothing; the request itself then fails on it.
pub fn entry_hosts(url: &str, token_endpoint: Option<&str>) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for u in std::iter::once(url).chain(token_endpoint) {
        if let Some(h) = reqwest::Url::parse(u)
            .ok()
            .and_then(|p| p.host_str().map(str::to_string))
            && !hosts.iter().any(|x| x.eq_ignore_ascii_case(&h))
        {
            hosts.push(h);
        }
    }
    hosts
}

/// Build a JSON-RPC 2.0 request object.
pub fn jsonrpc_request(id: i64, method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

impl HttpMcpClient {
    /// Create a client pointed at `url`.  `bearer` is attached as
    /// `Authorization: Bearer <token>` on every request when present.
    /// `refresh` carries the material needed to refresh the token on a 401.
    /// `guard` is this entry's host set (see [`entry_hosts`]).
    pub async fn connect(
        url: &str,
        bearer: Option<String>,
        refresh: Option<RefreshCtx>,
        guard: HostGuard,
    ) -> Result<Self, McpError> {
        // `.no_proxy()`: a proxied request resolves the proxy's host, so the
        // guard would never see the real destination (#1297).
        let http = GuardedHttpClient::build(reqwest::Client::builder().no_proxy(), guard)
            .map_err(|e| McpError::Transport(e.to_string()))?;
        Ok(Self {
            http,
            url: url.to_string(),
            bearer: Arc::new(Mutex::new(bearer)),
            session_id: Mutex::new(None),
            next_id: AtomicI64::new(1),
            refresh: refresh.map(Arc::new),
        })
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let mut retried = false;
        loop {
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            let mut req = self
                .http
                .post(&self.url)
                .map_err(McpError::Transport)?
                .header("Content-Type", "application/json")
                .header("Accept", "application/json, text/event-stream")
                .header("MCP-Protocol-Version", PROTOCOL_VERSION)
                .json(&jsonrpc_request(id, method, params.clone()));
            let sent = self.bearer.lock().unwrap().clone();
            if let Some(tok) = &sent {
                req = req.bearer_auth(tok);
            }
            if let Some(sid) = self.session_id.lock().unwrap().clone() {
                req = req.header("Mcp-Session-Id", sid);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| McpError::Transport(error_with_origin(&e)))?;
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
                // Attempt one refresh if we have refresh material and haven't
                // already retried. Avoids an infinite refresh loop.
                if !retried && let Some(ctx) = &self.refresh {
                    // Spawned so that a tool-call timeout cannot cancel it.
                    let renewed = tokio::spawn(renew_bearer(
                        self.http.clone(),
                        ctx.clone(),
                        self.bearer.clone(),
                        sent,
                    ))
                    .await
                    .map_err(|e| McpError::Transport(e.to_string()))?;
                    if renewed {
                        retried = true;
                        continue; // retry the loop with the new token
                    }
                }
                return Err(McpError::Unauthorized);
            }
            // Capture session id minted on initialize.
            if let Some(sid) = resp
                .headers()
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
            {
                *self.session_id.lock().unwrap() = Some(sid.to_string());
            }
            if let Some(refused) = crate::sandbox::reqwest_guard::refused_redirect(&resp) {
                return Err(McpError::Transport(format!(
                    "{refused}; if the server has moved, update its URL"
                )));
            }
            if !resp.status().is_success() {
                return Err(McpError::Transport(format!("HTTP {}", resp.status())));
            }
            let body = resp
                .text()
                .await
                .map_err(|e| McpError::Transport(error_with_origin(&e)))?;
            let events = parse_sse_events(&body);
            // Check for a JSON-RPC error in the matched event.
            if let Some(ev) = events
                .iter()
                .find(|e| e.get("id").and_then(|i| i.as_i64()) == Some(id))
                && let Some(err) = ev.get("error")
            {
                return Err(McpError::Rpc(err.to_string()));
            }
            return Ok(jsonrpc_result_for(&events, id)
                .cloned()
                .unwrap_or(Value::Null));
        }
    }

    /// Exchange the MCP `initialize` handshake.
    pub async fn initialize(&mut self) -> Result<InitializeInfo, McpError> {
        let res = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "mur-agent-runtime", "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        // MCP lifecycle: send `notifications/initialized` after the response.
        let _ = self
            .request("notifications/initialized", serde_json::json!({}))
            .await;
        InitializeInfo::from_result(&res).map_err(McpError::Protocol)
    }

    pub async fn list_tools(&self) -> Result<Vec<ToolInfo>, McpError> {
        let res = self.request("tools/list", json!({})).await?;
        ToolInfo::list_from_result(&res).map_err(McpError::Protocol)
    }

    pub async fn call_tool(&self, name: &str, args: Value) -> Result<Value, McpError> {
        self.request("tools/call", json!({"name": name, "arguments": args}))
            .await
    }

    /// Send an HTTP DELETE to terminate the session (best-effort).
    pub async fn shutdown(self) {
        if let Some(sid) = self.session_id.into_inner().unwrap() {
            let Ok(req) = self.http.delete(&self.url) else {
                return;
            };
            let mut req = req
                .header("Mcp-Session-Id", sid)
                .header("MCP-Protocol-Version", PROTOCOL_VERSION);
            let bearer = self.bearer.lock().unwrap().clone();
            if let Some(tok) = bearer {
                req = req.bearer_auth(tok);
            }
            let _ = req.send().await;
        }
    }
}

#[cfg(test)]
#[path = "http_mcp_client_tests.rs"]
mod tests;
