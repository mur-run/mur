//! MCP client — stdio (subprocess) and HTTP (Streamable HTTP) transports.
//!
//! `McpClient` is a dispatch enum over `StdioMcpClient` and `HttpMcpClient`.
//! Use `McpClient::connect` to pick the right variant based on the server entry.

use crate::sandbox::SandboxPolicy;
use mur_common::agent::{ENV_MCP_DENY_HOSTS, McpAuth, McpServerEntry};
use serde_json::{Value, json};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::Mutex;

/// How much of a dead child's stderr to read back, and how many of its trailing
/// lines to quote. A crashing server can have written megabytes; the failure
/// reason is almost always in the last handful of lines.
const STDERR_TAIL_BYTES: u64 = 8 * 1024;
const STDERR_TAIL_LINES: usize = 5;

#[cfg(unix)]
mod fd_handoff;
#[cfg(unix)]
mod research_keys;
mod state_key;
mod stop;
pub use stop::{StopOutcome, TERM_GRACE};

/// Last non-empty lines of a child's stderr, joined for a single-line error.
/// `None` when the child said nothing, so the caller can omit the clause
/// entirely rather than print an empty one.
fn tail_lines(raw: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(raw);
    let mut lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .rev()
        .take(STDERR_TAIL_LINES)
        .collect();
    if lines.is_empty() {
        return None;
    }
    lines.reverse();
    Some(lines.join(" | "))
}

/// Stdio (subprocess) MCP transport.
pub struct StdioMcpClient {
    /// Raw std child — used for kill/wait in `shutdown`.
    child: Mutex<std::process::Child>,
    /// `None` once [`StdioMcpClient::stop`] closed it (MCP stdio shutdown,
    /// step 1); a request after that fails as a closed stream.
    stdin: Mutex<Option<ChildStdin>>,
    stdout: Mutex<Lines<BufReader<ChildStdout>>>,
    /// Piped stderr, available once via `take_stderr()`. Callers should drain
    /// this in a background task to prevent the child's stderr buffer filling.
    stderr: Mutex<Option<std::process::ChildStderr>>,
    next_id: Mutex<u64>,
    pub server_name: String,
    /// The egress proxy token this child was handed, revoked when this
    /// client generation drops. Declared last so it is revoked after the
    /// child is killed and reaped in `Drop`.
    _proxy_lease: Option<crate::sandbox::egress_proxy::TokenLease>,
}

/// Dispatch enum over stdio and HTTP MCP transports.
///
/// Use [`McpClient::connect`] to construct; callers hold `McpClient` and call
/// the same `initialize` / `list_tools` / `call_tool` / `shutdown` surface
/// regardless of transport.
pub enum McpClient {
    Stdio(Box<StdioMcpClient>),
    Http(Box<super::http_mcp_client::HttpMcpClient>),
}

impl McpClient {
    /// Connect to an MCP server, choosing the transport from the entry:
    /// - `entry.url` is `Some` → Streamable HTTP transport (`HttpMcpClient`)
    /// - `entry.url` is `None` → stdio subprocess (`StdioMcpClient`)
    pub async fn connect(
        entry: &McpServerEntry,
        policy: &SandboxPolicy,
        proxy: Option<&crate::sandbox::egress_proxy::EgressProxyHandle>,
        ssh: Option<&crate::tools::bash_env::SshChild>,
    ) -> Result<Self, McpError> {
        if let Some(url) = &entry.url {
            use super::http_mcp_client::{HttpMcpClient, entry_hosts};
            // `Off` is air-gapped for the runtime's own clients too. Refuse
            // here with the reason, rather than handing back a client whose
            // every request dies on `HostGuard::off()` with a generic error.
            if policy.network_off() {
                return Err(McpError::Transport(format!(
                    "remote MCP server `{}` refused: entitlements.network.outbound.mode \
                     is `off`, which blocks every outbound connection",
                    entry.name
                )));
            }
            let token_endpoint = match &entry.auth {
                Some(McpAuth::Oauth(o)) => Some(o.token_endpoint.as_str()),
                _ => None,
            };
            let guard =
                crate::sandbox::reqwest_guard::HostGuard::exact(entry_hosts(url, token_endpoint));
            let bearer = resolve_bearer(&entry.auth).await?;
            let refresh = build_refresh_ctx(&entry.auth).await;
            let client = HttpMcpClient::connect(url, bearer, refresh, guard).await?;
            Ok(McpClient::Http(Box::new(client)))
        } else {
            let client = StdioMcpClient::spawn(entry, policy, proxy, ssh).await?;
            Ok(McpClient::Stdio(Box::new(client)))
        }
    }

    pub async fn take_stderr(&self) -> Option<std::process::ChildStderr> {
        match self {
            McpClient::Stdio(c) => c.take_stderr().await,
            McpClient::Http(_) => None,
        }
    }

    pub async fn initialize(&mut self) -> Result<InitializeInfo, McpError> {
        match self {
            McpClient::Stdio(c) => c.initialize().await,
            McpClient::Http(c) => c.initialize().await,
        }
    }

    pub async fn list_tools(&self) -> Result<Vec<ToolInfo>, McpError> {
        match self {
            McpClient::Stdio(c) => c.list_tools().await,
            McpClient::Http(c) => c.list_tools().await,
        }
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, McpError> {
        match self {
            McpClient::Stdio(c) => c.call_tool(name, arguments).await,
            McpClient::Http(c) => c.call_tool(name, arguments).await,
        }
    }

    pub async fn shutdown(self) {
        match self {
            McpClient::Stdio(c) => c.shutdown().await,
            McpClient::Http(c) => c.shutdown().await,
        }
    }
}

/// Resolve a bearer token from the entry's auth config.
/// Returns `Ok(Some(token))` for Bearer or OAuth auth, `Ok(None)` when no
/// auth is configured or the token cannot be resolved.
async fn resolve_bearer(auth: &Option<McpAuth>) -> Result<Option<String>, McpError> {
    match auth {
        Some(McpAuth::Bearer { token }) => Ok(token.resolve_to_string().await),
        Some(McpAuth::Oauth(o)) => Ok(o.access_token.resolve_to_string().await),
        None => Ok(None),
    }
}

/// Build a `RefreshCtx` when the entry carries OAuth auth with a resolvable
/// refresh token. Returns `None` for Bearer auth, no-auth, or when the
/// refresh token cannot be resolved.
async fn build_refresh_ctx(auth: &Option<McpAuth>) -> Option<super::http_mcp_client::RefreshCtx> {
    let McpAuth::Oauth(o) = auth.as_ref()? else {
        return None;
    };
    let refresh_token_ref = o.refresh_token.clone()?;
    let refresh_token = refresh_token_ref.resolve_to_string().await?;
    Some(super::http_mcp_client::RefreshCtx {
        token_endpoint: o.token_endpoint.clone(),
        client_id: o.client_id.clone(),
        refresh_token: tokio::sync::Mutex::new(refresh_token),
        refresh_token_ref,
        access_token_ref: o.access_token.clone(),
        saves: Default::default(),
    })
}

#[derive(Debug)]
pub struct InitializeInfo {
    pub server_name: String,
    pub server_version: String,
    pub protocol_version: String,
}

#[derive(Debug, Clone)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("mcp server closed stdout")]
    StreamClosed,
    #[error("mcp error: {0}")]
    Server(String),
    /// HTTP / network transport failure (Streamable HTTP transport).
    #[error("transport: {0}")]
    Transport(String),
    /// JSON-RPC error object returned by the server.
    #[error("rpc error: {0}")]
    Rpc(String),
    /// Unexpected response shape from the server.
    #[error("protocol: {0}")]
    Protocol(String),
    /// Server returned HTTP 401 Unauthorized.
    #[error("unauthorized")]
    Unauthorized,
    /// A `kind: serena` entry failed its per-spawn gate; nothing was spawned.
    #[error(transparent)]
    Serena(Box<crate::mcp::serena::SerenaEntryError>),
}

impl McpError {
    /// The server answered the request — with a JSON-RPC error, but it
    /// answered, so it is no longer running that request (though what the
    /// tool started before failing, e.g. a page load, may still be going).
    /// Every other variant is a local or transport failure: the request may
    /// have reached the server and may still be running there.
    pub fn is_server_reply(&self) -> bool {
        matches!(self, Self::Rpc(_))
    }
}

impl InitializeInfo {
    /// Build from a JSON-RPC `result` value returned by the `initialize` method.
    /// Returns `Err(reason)` if the shape is completely wrong (empty strings are
    /// tolerated as the stdio path does via `unwrap_or_default`).
    pub fn from_result(result: &Value) -> Result<Self, String> {
        Ok(Self {
            server_name: result["serverInfo"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            server_version: result["serverInfo"]["version"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            protocol_version: result["protocolVersion"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        })
    }
}

impl ToolInfo {
    /// Build a list of `ToolInfo` from a JSON-RPC `result` value returned by
    /// the `tools/list` method. Missing or malformed `tools` array yields an
    /// empty list (mirrors the stdio path which uses `unwrap_or_default`).
    pub fn list_from_result(result: &Value) -> Result<Vec<Self>, String> {
        let tools = result["tools"].as_array().cloned().unwrap_or_default();
        Ok(tools
            .into_iter()
            .map(|t| ToolInfo {
                name: t["name"].as_str().unwrap_or_default().to_string(),
                description: t["description"].as_str().unwrap_or_default().to_string(),
                input_schema: t["inputSchema"].clone(),
            })
            .collect())
    }
}

impl StdioMcpClient {
    /// Spawn an MCP server subprocess under the given sandbox policy.
    ///
    /// Uses `sandbox::child::spawn_sandboxed` so that on Linux and macOS the
    /// child inherits the supervisor's Landlock / seccomp / SBPL restrictions
    /// (B1 Tasks 2–3).  Sync stdin / stdout handles from `std::process::Child`
    /// are promoted to async via `ChildStdin::from_std` / `ChildStdout::from_std`.
    pub async fn spawn(
        entry: &McpServerEntry,
        policy: &SandboxPolicy,
        proxy: Option<&crate::sandbox::egress_proxy::EgressProxyHandle>,
        ssh: Option<&crate::tools::bash_env::SshChild>,
    ) -> Result<Self, McpError> {
        // Resolve a bare `mur-mcp-server` command to the bundled absolute path
        // (ensured under ~/.mur/mcp-servers by the supervisor's self-heal) so it
        // launches on installs where only `mur` is on PATH. Every other bare
        // command resolves against the AUGMENTED PATH — the ambient one plus
        // the standard install dirs a GUI/launchd parent omits — so which
        // binary `command: node` names does not depend on who spawned the
        // runtime (terminal vs service vs Hub sidecar), and matches what the
        // B0 admission checks hashed (`supervisor_runner::mcp_server_binaries`
        // resolves against the same augmented PATH). Falls back to the
        // command as-written when nothing resolves, preserving the
        // add-before-install workflow: the spawn then fails with the OS error.
        // Under an allowlist the seal's own search dirs lead that PATH
        // (`sandbox::search_dirs::mcp_child_path`), so a shebang's
        // `env node` finds the binary the seal granted, not a shim dir's.
        // Serena gate first: a refused preflight must spawn nothing.
        let serena = crate::mcp::serena::launch_additions(entry, policy.agent_home())
            .map_err(|e| McpError::Serena(Box::new(e)))?;
        let aug_path = crate::sandbox::search_dirs::mcp_child_path(policy.spawn_mode);
        // Shared with B0 rule 6 and `mur agent doctor`: all three must judge
        // the file this spawn execs, bundled-server redirect included.
        let resolved: std::borrow::Cow<'_, str> =
            match mur_common::exec::resolve_mcp_launch_in(&aug_path, &entry.command) {
                Ok(p) => p.to_string_lossy().into_owned().into(),
                Err(_) => std::borrow::Cow::Borrowed(entry.command.as_str()),
            };
        let mut std_cmd = std::process::Command::new(resolved.as_ref());
        std_cmd
            .args(&entry.args)
            // The server's own subprocesses (`npx` re-execing node, a shell
            // step) must resolve identically, so the child gets the same
            // PATH — seal dirs first under an allowlist, ambient otherwise.
            .env("PATH", &aug_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Per-server egress: set HTTP_PROXY ONLY on this child's env (never the
        // runtime's) when the server declares a Restricted policy. Empty
        // otherwise ⇒ byte-for-byte the previous behavior.
        let (proxy_env, proxy_lease) = proxy_lease_for(entry, proxy);
        for (k, v) in proxy_env {
            std_cmd.env(k, v);
        }
        for (k, v) in scratch_env_for(policy) {
            std_cmd.env(k, v);
        }
        // `parallel_jobs` records its run from this child (#2320).
        if let Some((k, v)) = policy
            .agent_home()
            .and_then(crate::agent_paths::run_owner_env)
        {
            std_cmd.env(k, v);
        }
        // mur-tools' compress/retrieve use the agent's own CCR store.
        if let Some((k, v)) = policy
            .agent_home()
            .and_then(crate::agent_paths::compress_store_env)
        {
            std_cmd.env(k, v);
        }
        if let Some((k, v)) = crate::sandbox::sealed_child_env(crate::sandbox::last_status()) {
            std_cmd.env(k, v);
        }
        // ssh: inherited socket out, proxy socket in (see `apply_ssh_env`).
        apply_ssh_env(&mut std_cmd, ssh);
        // Last, so neither an inherited nor a policy env var can move
        // `SERENA_HOME`, and the fixed `--project` follows the entry's args.
        for k in &serena.env_remove {
            std_cmd.env_remove(k);
        }
        std_cmd.envs(serena.env).args(serena.args);
        #[cfg(unix)]
        crate::sandbox::vlc_broker::arm_child(&mut std_cmd);
        // Spawn, handing a live browser its profile key (#2369) and the
        // research gateway its search keys.
        let mut child = state_key::spawn(std_cmd, entry, policy)?;

        let raw_stdin = child.stdin.take().ok_or(McpError::StreamClosed)?;
        let raw_stdout = child.stdout.take().ok_or(McpError::StreamClosed)?;
        let raw_stderr = child.stderr.take();
        let stdin = ChildStdin::from_std(raw_stdin)?;
        let stdout = ChildStdout::from_std(raw_stdout)?;

        Ok(Self {
            child: Mutex::new(child),
            stdin: Mutex::new(Some(stdin)),
            stdout: Mutex::new(BufReader::new(stdout).lines()),
            stderr: Mutex::new(raw_stderr),
            next_id: Mutex::new(1),
            server_name: entry.name.clone(),
            _proxy_lease: proxy_lease,
        })
    }

    /// Take the child's stderr handle for background draining. Returns `None`
    /// if already taken or if the child was spawned without a piped stderr.
    pub async fn take_stderr(&self) -> Option<std::process::ChildStderr> {
        self.stderr.lock().await.take()
    }

    /// The last few lines the child wrote to stderr, consumed once.
    ///
    /// Only called after the child has exited: its write end is closed, so the
    /// read hits EOF instead of blocking. This is the operator's ONLY chance to
    /// see why it died during the handshake — the pool starts draining stderr
    /// *after* `initialize` succeeds, so a server killed by a sandbox EPERM on
    /// startup had its stderr discarded entirely, leaving an exit status that
    /// looks identical to a genuine crash (#1161).
    async fn stderr_tail(&self) -> Option<String> {
        let mut pipe = self.stderr.lock().await.take()?;
        let raw = tokio::task::spawn_blocking(move || {
            use std::io::Read;
            let mut buf = Vec::new();
            let _ = pipe.by_ref().take(STDERR_TAIL_BYTES).read_to_end(&mut buf);
            buf
        })
        .await
        .ok()?;
        tail_lines(&raw)
    }

    /// Send a JSON-RPC *notification* (no `id`, no response expected).
    /// Used for the MCP lifecycle `notifications/initialized` handshake step.
    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let req = json!({"jsonrpc": "2.0", "method": method, "params": params});
        let line = format!("{req}\n");
        let mut g = self.stdin.lock().await;
        let s = g.as_mut().ok_or(McpError::StreamClosed)?;
        s.write_all(line.as_bytes()).await?;
        s.flush().await?;
        Ok(())
    }

    /// Explain a closed stdout by looking at what happened to the child.
    ///
    /// A server that exited and a server that was killed both present as "no
    /// more lines". Naming the exit status turns an hour of guessing into one
    /// line — a macOS binary killed for a stale code-signing cache reports
    /// `signal 9` here and nothing at all in stderr (#791).
    async fn stream_closed_error(&self) -> McpError {
        let status = {
            let mut child = self.child.lock().await;
            child.try_wait()
        };
        match status {
            Ok(Some(st)) => {
                let mut msg = format!(
                    "mcp server `{}` exited before replying ({st})",
                    self.server_name
                );
                if let Some(tail) = self.stderr_tail().await {
                    msg.push_str(&format!("; stderr: {tail}"));
                }
                McpError::Server(msg)
            }
            // Still alive, or we cannot tell — say so rather than implying an exit.
            Ok(None) => McpError::StreamClosed,
            Err(e) => McpError::Server(format!(
                "mcp server `{}` closed stdout; wait failed: {e}",
                self.server_name
            )),
        }
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = {
            let mut g = self.next_id.lock().await;
            let v = *g;
            *g += 1;
            v
        };
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let line = format!("{req}\n");
        {
            let mut g = self.stdin.lock().await;
            let s = g.as_mut().ok_or(McpError::StreamClosed)?;
            s.write_all(line.as_bytes()).await?;
            s.flush().await?;
        }
        let mut stdout = self.stdout.lock().await;
        loop {
            let next = stdout.next_line().await?;
            let line = match next {
                Some(l) => l,
                None => return Err(self.stream_closed_error().await),
            };
            let v: Value = serde_json::from_str(&line)?;
            if v.get("id") == Some(&json!(id)) {
                if let Some(err) = v.get("error") {
                    return Err(McpError::Rpc(err.to_string()));
                }
                return Ok(v.get("result").cloned().unwrap_or(json!(null)));
            }
            // notifications (no matching id) — ignore for now
        }
    }

    pub async fn initialize(&mut self) -> Result<InitializeInfo, McpError> {
        let res = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {"name": "mur-agent-runtime", "version": "0.1.0"}
                }),
            )
            .await?;
        // MCP lifecycle step 3: the client MUST send `notifications/initialized`
        // after the `initialize` response, otherwise spec-compliant servers
        // reject every subsequent request (`tools/list`, `tools/call`) with
        // "Not initialized". Universal — required by all MCP servers, not just ours.
        self.notify("notifications/initialized", json!({})).await?;
        InitializeInfo::from_result(&res).map_err(McpError::Server)
    }

    pub async fn list_tools(&self) -> Result<Vec<ToolInfo>, McpError> {
        let res = self.request("tools/list", json!({})).await?;
        ToolInfo::list_from_result(&res).map_err(McpError::Server)
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, McpError> {
        self.request("tools/call", json!({"name": name, "arguments": arguments}))
            .await
    }

    pub async fn shutdown(mut self) {
        // `StdioMcpClient` implements `Drop`, so `self.child` (a `Mutex<..>`
        // field) cannot be moved out of `self` (E0509) — use `get_mut()` on
        // the `&mut self` binding instead, which only borrows the field.
        let child = self.child.get_mut();
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for StdioMcpClient {
    /// Safety net for paths that never reach `shutdown()` — e.g. the pool
    /// evicting a client whose last `Arc` reference was just dropped, or
    /// `McpPool::client()` bailing out of `initialize()` before `shutdown()`
    /// is called. `std::process::Child` (unlike `tokio::process::Child`) has
    /// no background reaper, so an un-waited child becomes a permanent
    /// zombie once it exits. `kill()` + `wait()` are synchronous std calls
    /// and are safe to run directly here.
    fn drop(&mut self) {
        let child = self.child.get_mut();
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Env vars that scope a policied MCP child to its allowlist via the egress
/// proxy. Returns empty (no change vs today) unless the server is `Restricted`
/// AND a proxy is available. NEVER set these on the runtime's own environment —
/// only on the child `Command` (Global Constraint: env isolation, so the
/// agent's own LLM/cc-proxy path is never affected).
///
/// Test-only: the token is revoked as soon as this returns. A spawn uses
/// [`proxy_lease_for`], which hands the lease to the client so the token lives
/// exactly as long as that client generation.
#[cfg(test)]
pub fn proxy_env_for(
    entry: &McpServerEntry,
    proxy: Option<&crate::sandbox::egress_proxy::EgressProxyHandle>,
) -> Vec<(String, String)> {
    proxy_lease_for(entry, proxy).0
}

/// The test-only `proxy_env_for` plus the lease on the token the env carries. `None`
/// exactly when the env is empty.
pub fn proxy_lease_for(
    entry: &McpServerEntry,
    proxy: Option<&crate::sandbox::egress_proxy::EgressProxyHandle>,
) -> (
    Vec<(String, String)>,
    Option<crate::sandbox::egress_proxy::TokenLease>,
) {
    let (Some(net), Some(proxy)) = (entry.network.as_ref(), proxy) else {
        return (vec![], None);
    };
    let broad = match net.mode {
        mur_common::agent::McpNetMode::Restricted => false,
        mur_common::agent::McpNetMode::BroadAudited => true,
        mur_common::agent::McpNetMode::Inherit | mur_common::agent::McpNetMode::Off => {
            return (vec![], None);
        }
    };
    let lease = proxy.lease_server(
        &entry.name,
        net.allow_hosts.clone(),
        net.deny_hosts.clone(),
        broad,
    );
    let url = format!("http://{}:x@{}", lease.token(), proxy.addr);
    let no_proxy = "127.0.0.1,localhost,::1".to_string();
    let mut env = vec![
        ("HTTP_PROXY".into(), url.clone()),
        ("HTTPS_PROXY".into(), url.clone()),
        ("http_proxy".into(), url.clone()),
        ("https_proxy".into(), url),
        ("NO_PROXY".into(), no_proxy.clone()),
        ("no_proxy".into(), no_proxy),
    ];
    // Also hand the deny list to the child directly (not just the proxy):
    // the proxy only sees this child's tier-1 (reqwest-style) connections.
    // A cooperating child that opens its own connections the proxy can't
    // observe (e.g. mur-research-gateway's tier-2/3 browser subprocesses —
    // see its `browser.rs` module doc) reads this env var to self-enforce
    // the SAME operator deny-hosts overlay. See mur-common's
    // `ENV_MCP_DENY_HOSTS` doc for the shared-const rationale.
    if !net.deny_hosts.is_empty() {
        env.push((ENV_MCP_DENY_HOSTS.to_string(), net.deny_hosts.join(",")));
    }
    (env, Some(lease))
}

/// `TMPDIR`/`TMP`/`TEMP` for an MCP server child: the policy's granted
/// scratch dir, or nothing (inherited env stands).
pub(crate) fn scratch_env_for(policy: &SandboxPolicy) -> Vec<(String, String)> {
    policy
        .scratch_dir
        .as_deref()
        .map(|d| crate::agent_paths::scratch_env(d).to_vec())
        .unwrap_or_default()
}

/// The env var carrying the user's ssh-agent socket, which an MCP child
/// must never inherit from the runtime.
const INHERITED_SSH_AGENT_ENV: &str = "SSH_AUTH_SOCK";

/// Same rule as bash (`bash_env.rs`): drop the runtime's inherited ssh-agent
/// socket, then hand the child the proxy socket and the pinned ssh client
/// settings when the proxy runs. With no proxy the key stays removed — an MCP server that
/// runs commands must never sign with the user's real agent, around the
/// ssh-agent proxy.
fn apply_ssh_env(cmd: &mut std::process::Command, ssh: Option<&crate::tools::bash_env::SshChild>) {
    cmd.env_remove(INHERITED_SSH_AGENT_ENV);
    cmd.envs(crate::tools::bash_env::ssh_child_env(ssh));
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_common::agent::{McpNetMode, McpServerNetwork};
    use std::collections::HashMap;

    #[test]
    fn mcp_child_gets_the_proxy_socket_never_the_inherited_one() {
        use crate::tools::bash_env::SshChild;
        let inherited = "/tmp/agent.sock";
        let proxy = std::path::PathBuf::from("/h/agents/a/ssh-agent.sock");

        // Proxy running: the child's SSH_AUTH_SOCK is the proxy path.
        let mut cmd = std::process::Command::new("true");
        cmd.env(INHERITED_SSH_AGENT_ENV, inherited);
        apply_ssh_env(
            &mut cmd,
            Some(&SshChild {
                sock: proxy.clone(),
                client: None,
            }),
        );
        let got: Vec<_> = cmd
            .get_envs()
            .filter(|(k, _)| *k == INHERITED_SSH_AGENT_ENV)
            .collect();
        assert_eq!(
            got,
            vec![(
                std::ffi::OsStr::new(INHERITED_SSH_AGENT_ENV),
                Some(proxy.as_os_str())
            )]
        );

        // Proxy not running: the inherited socket is removed, no fallback.
        let mut cmd = std::process::Command::new("true");
        cmd.env(INHERITED_SSH_AGENT_ENV, inherited);
        apply_ssh_env(&mut cmd, None);
        let got: Vec<_> = cmd
            .get_envs()
            .filter(|(k, _)| *k == INHERITED_SSH_AGENT_ENV)
            .collect();
        // `None` value = explicitly removed, so the inherited one is dropped too.
        assert_eq!(
            got,
            vec![(std::ffi::OsStr::new(INHERITED_SSH_AGENT_ENV), None)]
        );
    }

    /// A command-running MCP server (Desktop Commander) starts bash, where a
    /// bare `ssh` must use the agent's pinned `known_hosts`, as in the bash
    /// tool: the seal denies `~/.ssh/known_hosts`.
    #[test]
    fn mcp_child_gets_the_same_pinned_ssh_as_bash() {
        use crate::tools::bash_env::{SshChild, ssh_child_env};
        let ssh = SshChild {
            sock: "/h/agents/a/ssh-agent.sock".into(),
            client: Some(crate::tools::ssh_client_env::SshClientEnv::for_test(
                "/h/agents/a",
            )),
        };
        let mut cmd = std::process::Command::new("true");
        apply_ssh_env(&mut cmd, Some(&ssh));
        for key in ["GIT_SSH_COMMAND", "BASH_FUNC_ssh%%"] {
            let want = ssh_child_env(Some(&ssh))
                .into_iter()
                .find(|(k, _)| k == key)
                .unwrap()
                .1;
            let got = cmd.get_envs().find(|(k, _)| *k == key).and_then(|(_, v)| v);
            assert_eq!(got, Some(std::ffi::OsStr::new(&want)), "{key}");
        }
    }

    #[test]
    fn stderr_tail_quotes_the_last_lines_and_nothing_when_silent() {
        // The line that went missing in practice: a sandbox EPERM on the state
        // dir the server writes at startup. It exits 1; without this the error
        // is indistinguishable from a genuine crash (#1161).
        let raw = b"boot\n\nEACCES: permission denied, mkdir '/Users/d/.claude-server-commander'\n";
        let tail = tail_lines(raw).unwrap();
        assert!(tail.contains("EACCES"));
        assert!(!tail.contains("\n"), "must stay one line: {tail}");
        assert!(!tail.contains(" |  |"), "blank lines dropped, not joined");

        // Only the trailing window survives, in original order.
        let many: Vec<String> = (1..=20).map(|i| format!("line{i}")).collect();
        let tail = tail_lines(many.join("\n").as_bytes()).unwrap();
        assert_eq!(tail, "line16 | line17 | line18 | line19 | line20");

        // A silent child gets no clause at all.
        assert!(tail_lines(b"").is_none());
        assert!(tail_lines(b"\n  \n").is_none());
    }

    #[test]
    fn proxy_env_only_for_restricted_servers() {
        let base = McpServerEntry {
            name: "x".into(),
            command: "npx".into(),
            ..Default::default()
        };

        // No policy → no env (byte-for-byte today).
        assert!(proxy_env_for(&base, None).is_empty());

        // Restricted but no proxy handle → still empty (defensive).
        let mut restricted = base.clone();
        restricted.network = Some(McpServerNetwork {
            mode: McpNetMode::Restricted,
            allow_hosts: vec!["example.com".into()],
            deny_hosts: vec![],
            authorization: None,
        });
        assert!(proxy_env_for(&restricted, None).is_empty());

        // Restricted + proxy → HTTP_PROXY/HTTPS_PROXY/NO_PROXY set; loopback in NO_PROXY.
        let handle = crate::sandbox::egress_proxy::EgressProxyHandle::for_test(
            "127.0.0.1:9".parse().unwrap(),
        );
        let env: HashMap<_, _> = proxy_env_for(&restricted, Some(&handle))
            .into_iter()
            .collect();
        assert!(env.get("HTTP_PROXY").unwrap().contains("@127.0.0.1:9"));
        assert!(env.get("HTTPS_PROXY").unwrap().contains("@127.0.0.1:9"));
        assert!(env.get("NO_PROXY").unwrap().contains("127.0.0.1"));

        // Inherit/None mode → no env even with a proxy.
        let mut inherit = base.clone();
        inherit.network = Some(McpServerNetwork {
            mode: McpNetMode::Inherit,
            allow_hosts: vec![],
            deny_hosts: vec![],
            authorization: None,
        });
        assert!(proxy_env_for(&inherit, Some(&handle)).is_empty());
    }

    /// The operator's `--deny-host` overlay must reach the child directly
    /// (not just the proxy), so a cooperating child whose own subprocesses
    /// bypass the proxy (mur-research-gateway's browser tiers) can
    /// self-enforce it. See mur-common's `ENV_MCP_DENY_HOSTS` doc.
    #[test]
    fn proxy_env_includes_deny_hosts_for_cooperating_children() {
        let base = McpServerEntry {
            name: "research-gateway".into(),
            command: "mur-research-gateway".into(),
            ..Default::default()
        };
        let mut broad_audited = base.clone();
        broad_audited.network = Some(McpServerNetwork {
            mode: McpNetMode::BroadAudited,
            allow_hosts: vec![],
            deny_hosts: vec!["blocked.example".into()],
            authorization: None,
        });
        let handle = crate::sandbox::egress_proxy::EgressProxyHandle::for_test(
            "127.0.0.1:9".parse().unwrap(),
        );
        let env: HashMap<_, _> = proxy_env_for(&broad_audited, Some(&handle))
            .into_iter()
            .collect();
        assert_eq!(
            env.get(ENV_MCP_DENY_HOSTS).map(String::as_str),
            Some("blocked.example")
        );

        // Empty deny_hosts → no env var emitted at all (nothing to enforce).
        let mut no_deny = base.clone();
        no_deny.network = Some(McpServerNetwork {
            mode: McpNetMode::BroadAudited,
            allow_hosts: vec![],
            deny_hosts: vec![],
            authorization: None,
        });
        let env: HashMap<_, _> = proxy_env_for(&no_deny, Some(&handle)).into_iter().collect();
        assert!(!env.contains_key(ENV_MCP_DENY_HOSTS));
    }

    /// `McpClient::connect` picks the HTTP variant when the entry has a `url`.
    #[test]
    fn mcp_child_gets_scratch_env_only_when_granted() {
        let mut p = SandboxPolicy::default();
        assert!(scratch_env_for(&p).is_empty());
        p.scratch_dir = Some(std::path::PathBuf::from("/m/tmp/a"));
        let got = scratch_env_for(&p);
        for k in ["TMPDIR", "TMP", "TEMP"] {
            assert!(
                got.contains(&(k.to_string(), "/m/tmp/a".to_string())),
                "{k}: {got:?}"
            );
        }
    }

    /// A serena entry whose gate fails returns `McpError::Serena` and spawns
    /// nothing: the command does not exist, so a spawn attempt would surface
    /// as `Io` instead.
    #[tokio::test]
    async fn serena_gate_refuses_before_spawning() {
        let entry = McpServerEntry {
            name: "code-nav".into(),
            command: "/nonexistent/serena-never-spawned".into(),
            kind: Some(mur_common::agent::McpServerKind::Serena),
            project: Some(std::path::PathBuf::from("relative/repo")),
            ..Default::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("agents/a");
        let policy = SandboxPolicy {
            launch_chain: crate::sandbox::launch_chain::LaunchChain::new(&home),
            ..SandboxPolicy::default()
        };
        assert_eq!(policy.agent_home(), Some(home.as_path()));
        let err = StdioMcpClient::spawn(&entry, &policy, None, None)
            .await
            .err()
            .expect("gate must refuse");
        assert!(matches!(err, McpError::Serena(_)), "{err}");
        assert!(err.to_string().contains("`code-nav`"), "{err}");

        // The default policy has no agent home: refused, not guessed.
        let err = StdioMcpClient::spawn(&entry, &SandboxPolicy::default(), None, None)
            .await
            .err()
            .expect("no home must refuse");
        assert!(err.to_string().contains("no absolute agent"), "{err}");
    }

    #[tokio::test]
    async fn connect_picks_http_for_url_entry() {
        let entry = McpServerEntry {
            name: "remote".into(),
            url: Some("https://example.com/mcp".into()),
            ..Default::default()
        };
        let client = McpClient::connect(&entry, &SandboxPolicy::default(), None, None)
            .await
            .expect("connect should succeed for a url entry");
        assert!(
            matches!(client, McpClient::Http(_)),
            "expected Http variant for url entry"
        );
    }
}
