//! Lazy-cached MCP subprocess pool. One `McpPool` per agent; servers are
//! spawned on first use and reused for the agent's lifetime.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mur_common::agent::McpServerEntry;
use tokio::sync::Mutex;

use crate::protocol::mcp_client::{McpClient, McpError, ToolInfo};
use crate::sandbox::SandboxPolicy;
use crate::sandbox::egress_proxy::EgressProxyHandle;

pub use super::retire::MCP_STOP_SLICE;

/// Where the pool reads a server's current entry: the hot-reloaded profile.
/// Returns `None` for a server it does not know, and the boot entry is used.
pub type EntrySource = Box<dyn Fn(&str) -> Option<McpServerEntry> + Send + Sync>;

/// A warm client and the entry it was started from.
type Warm = (McpServerEntry, Arc<Mutex<McpClient>>);

/// One server's slot. Its lock is held while the server's old generation
/// exits and the new one connects, so concurrent callers for the same server
/// start one process between them (and share its client), while other
/// servers' slots stay free (#2561).
type Slot = Arc<Mutex<Option<Warm>>>;

pub struct McpPool {
    /// The enabled servers at boot. Which servers exist never changes under a
    /// running agent (adding or removing one is a restart); their entries can.
    entries: HashMap<String, McpServerEntry>,
    /// Set once by the supervisor; unset (tests) means the boot entries.
    live: std::sync::OnceLock<EntrySource>,
    policy: SandboxPolicy,
    /// Shared egress proxy for servers with a `Restricted` network policy.
    /// `None` when no server on this agent declares one (the common case).
    proxy: Option<EgressProxyHandle>,
    /// The ssh-agent proxy socket (and pinned git command) every stdio child
    /// receives. `None` when the proxy is not running.
    ssh: Option<crate::tools::bash_env::SshChild>,
    /// One slot per server, holding its warm client and the entry it was
    /// started from. This map's lock is held only to find or add a slot,
    /// never across an await on a server: one server's slow restart must not
    /// stall calls for the others (#2561).
    clients: Mutex<HashMap<String, Slot>>,
    /// Set when the agent stops, before any slot is reaped. A client that was
    /// still starting then (its slot busy, so the stop skipped it at the
    /// deadline) must not fill its slot afterwards: it stops the process it
    /// started and refuses the call (#2561).
    stopped: AtomicBool,
    /// Retired clients still being stopped in the background (eviction or
    /// agent stop), and the stop deadline they must all meet once set.
    retiring: super::retire::Retiring,
    /// (server, command) pairs whose Hub GUI refusal was already warned about:
    /// the refusal repeats on every call, the warning must not (#2676).
    refused: std::sync::Mutex<std::collections::HashSet<(String, String)>>,
}

impl McpPool {
    pub fn new(
        entries: Vec<McpServerEntry>,
        policy: SandboxPolicy,
        proxy: Option<EgressProxyHandle>,
        ssh: Option<crate::tools::bash_env::SshChild>,
    ) -> Arc<Self> {
        let map = entries.into_iter().map(|e| (e.name.clone(), e)).collect();
        Arc::new(Self {
            entries: map,
            live: std::sync::OnceLock::new(),
            policy,
            proxy,
            ssh,
            clients: Mutex::new(HashMap::new()),
            stopped: AtomicBool::new(false),
            retiring: super::retire::Retiring::default(),
            refused: std::sync::Mutex::default(),
        })
    }

    /// Mark the calling turn's tool call on `server` as in flight, so an
    /// `egress/denied` raised meanwhile names that turn. `None` outside a
    /// turn or when no server on this agent is behind the proxy.
    pub fn in_flight(&self, server: &str) -> Option<crate::sandbox::egress_proxy::InFlight> {
        let task = crate::tools::bash_jobs::current_task_id()?;
        Some(self.proxy.as_ref()?.in_flight(server, &task))
    }

    /// Read entries from the hot-reloaded profile from now on. Once; a second
    /// call is ignored.
    pub fn attach_live(&self, source: EntrySource) {
        let _ = self.live.set(source);
    }

    /// Serve each server's entry from the hot-reloaded profile, so an edited
    /// entry starts a new client generation on the next call.
    pub fn follow(&self, profile: Arc<crate::live_profile::LiveProfile>) {
        self.attach_live(Box::new(move |server| profile.mcp_entry(server)));
    }

    /// The servers this agent booted with, in no particular order. The set
    /// never changes under a running agent (D3).
    pub fn servers(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    /// The entry `server` should run under now: the live one when attached,
    /// else the boot one. `None` for a server this agent did not boot with.
    pub fn current_entry(&self, server: &str) -> Option<McpServerEntry> {
        let boot = self.entries.get(server)?;
        Some(
            self.live
                .get()
                .and_then(|f| f(server))
                .unwrap_or_else(|| boot.clone()),
        )
    }

    /// Return (or lazily spawn) the client for `server`.
    ///
    /// A warm client started from an entry that has since been hot-reloaded is
    /// retired and a new generation started from the current entry. A call
    /// still holding the old client finishes on it; the old one is then
    /// stopped gracefully in the background (`retire`). An old stdio client
    /// nobody holds has exited before the new one is started (#2543).
    pub async fn client(&self, server: &str) -> Result<Arc<Mutex<McpClient>>, McpError> {
        let entry = self.current_entry(server).ok_or_else(|| {
            McpError::Server(format!("no MCP server named `{server}` on this agent"))
        })?;
        // #2533: the live entry bypasses `enabled_mcp_servers()`, and the
        // reload gate is only one line — never spawn the Hub GUI from here.
        if mur_common::mcp_first_party::is_hub_gui_command(&entry.command) {
            let reason = crate::live_profile::mcp::hub_gui_refusal(&entry.command);
            // Warn once per (server, command); repeats are debug so a caller
            // that retries cannot flood the log. The error is unchanged.
            let first = self
                .refused
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert((server.to_string(), entry.command.clone()));
            if first {
                tracing::warn!(mcp = %server, reason = %reason, "MCP server not started");
            } else {
                tracing::debug!(mcp = %server, reason = %reason, "MCP server not started");
            }
            return Err(McpError::Server(format!("MCP server `{server}`: {reason}")));
        }
        let slot = self
            .clients
            .lock()
            .await
            .entry(server.to_string())
            .or_default()
            .clone();
        let mut guard = slot.lock().await;
        // Checked under the slot lock, so a stop that began while this call
        // waited for the slot is seen here.
        self.refuse_if_stopped(server)?;
        match guard.as_ref() {
            Some((started, c)) if *started == entry => return Ok(c.clone()),
            Some(_) => {
                tracing::info!(server = %server, "MCP entry changed; starting a new client generation");
                // A generation before this one may still be exiting; its
                // stop holds the exit lock the retirement below needs.
                self.retiring.exited(server).await;
                if let Some((_, old)) = guard.take() {
                    // Held by an in-flight call: stopped in the background
                    // once that lets go; the turn does not wait (spec
                    // "Mid-run eviction"). Idle: stopped first, below.
                    self.retiring.retire_before_restart(server.to_string(), old);
                }
            }
            None => {}
        }
        // Also reached with no warm client, when an earlier caller gave up
        // while the old generation was still exiting.
        self.retiring.exited(server).await;
        let entry = &entry;
        // serena loads (and may migrate) its config before answering
        // `initialize`, so hash before spawn and compare after (#1688).
        let serena_cfg = crate::mcp::serena::rewrite::fingerprint(entry, self.policy.agent_home());
        let mut client =
            McpClient::connect(entry, &self.policy, self.proxy.as_ref(), self.ssh.as_ref()).await?;
        client.initialize().await?;
        if let Some(warning) = serena_cfg.and_then(|fp| fp.rewritten()) {
            tracing::warn!(server = %server, "{warning}");
        }

        // Drain child stderr in a background thread so the pipe never fills.
        if let Some(stderr) = client.take_stderr().await {
            let server_name = server.to_string();
            tokio::task::spawn_blocking(move || {
                use std::io::{BufRead, BufReader};
                for line in BufReader::new(stderr).lines() {
                    match line {
                        Ok(l) if is_noteworthy_stderr(&l) => {
                            tracing::warn!(server = %server_name, "mcp stderr: {l}")
                        }
                        Ok(l) => tracing::debug!(server = %server_name, "mcp stderr: {l}"),
                        Err(_) => break,
                    }
                }
            });
        }

        let shared = Arc::new(Mutex::new(client));
        *guard = Some((entry.clone(), shared.clone()));
        // Checked after the fill, under the slot lock: a stop that began before
        // this point set `stopped` before it tried this slot, so either it
        // finds the client above or this check sees the flag. The stop could
        // not wait for this slot past its deadline, so stop the process here.
        if let Err(refused) = self.refuse_if_stopped(server) {
            drop(shared);
            if let Some((_, client)) = guard.take()
                && let Ok(client) = Arc::try_unwrap(client)
            {
                let end = tokio::time::Instant::now() + MCP_STOP_SLICE;
                let _ = client.into_inner().stop_by(end).await;
            }
            return Err(refused);
        }
        Ok(shared)
    }

    fn refuse_if_stopped(&self, server: &str) -> Result<(), McpError> {
        match self.stopped.load(Ordering::SeqCst) {
            true => Err(McpError::Server(format!(
                "MCP pool is stopped; not starting `{server}`"
            ))),
            false => Ok(()),
        }
    }

    /// List tools exposed by `server`, spawning it if needed.
    pub async fn list_tools(&self, server: &str) -> Result<Vec<ToolInfo>, McpError> {
        let c = self.client(server).await?;
        c.lock().await.list_tools().await
    }

    /// Stop every warm client and every retiring one within
    /// `MCP_STOP_SLICE`: each
    /// stdio server gets its stdin closed at once, so all of them stop (and
    /// a browser exports) concurrently inside the caller's slice.
    pub async fn shutdown(&self) {
        self.shutdown_by(tokio::time::Instant::now() + MCP_STOP_SLICE)
            .await;
    }

    /// [`shutdown`](Self::shutdown) inside the caller's slice of a stop.
    pub async fn shutdown_by(&self, deadline: tokio::time::Instant) {
        // Before reaping: from here on, a client that fills its slot late is
        // refused (see `stopped`).
        self.stopped.store(true, Ordering::SeqCst);
        let slots: Vec<_> = self.clients.lock().await.drain().collect();
        self.retiring.begin_stop(deadline);
        for (name, slot) in slots {
            // A slot is busy while its server restarts; wait for that, but
            // not past the stop deadline.
            let Ok(mut warm) = tokio::time::timeout_at(deadline, slot.lock()).await else {
                tracing::warn!(server = %name, "MCP server still starting at the stop deadline");
                continue;
            };
            if let Some((_, c)) = warm.take() {
                self.retiring.retire(name, c);
            }
        }
        self.retiring.join(deadline).await;
    }
}

/// Whether a child MCP server's stderr line should surface at `warn!` instead
/// of `debug!`. Routine chatter stays at debug so a chatty server cannot flood
/// the agent log — but a child's own WARN/ERROR is often the operator's ONLY
/// signal that the server degraded rather than failed outright: a secret ref
/// that silently fell back to a default leaves a working-but-wrong config with
/// no other trace.
// ponytail: substring match on the level marker — covers the tracing /
// env_logger style output MUR's own servers emit. Widen the match rather than
// parsing per-server log formats.
fn is_noteworthy_stderr(line: &str) -> bool {
    line.contains("WARN") || line.contains("ERROR")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::SandboxPolicy;

    #[test]
    fn child_warnings_surface_above_debug_but_chatter_does_not() {
        // The line that went missing in practice: the research gateway warns
        // that a keychain-backed brave_api_key_ref did not resolve, then
        // silently falls back to a keyless search path. Logged at debug!, it
        // never reached the agent log and the degraded config looked healthy.
        assert!(is_noteworthy_stderr(
            "2026-08-03T09:01:20Z  WARN mur_research_gateway: brave_api_key_ref did not resolve"
        ));
        assert!(is_noteworthy_stderr("ERROR failed to open index"));
        // Routine chatter stays at debug — a per-call audit line must not
        // promote itself into the operator's warning stream.
        assert!(!is_noteworthy_stderr(
            r#"INFO research_gateway_audit: {"verb":"search","outcome":"ok"}"#
        ));
        assert!(!is_noteworthy_stderr("starting up"));
    }

    #[tokio::test]
    async fn unknown_server_returns_error() {
        let pool = McpPool::new(vec![], SandboxPolicy::default(), None, None);
        match pool.client("nonexistent").await {
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("nonexistent"),
                    "error should name the server: {msg}"
                );
            }
            Ok(_) => panic!("expected error for unknown server"),
        }
    }

    /// #2533 gap 1: a live entry hot-edited onto the Hub GUI is refused at
    /// the pool, before anything is spawned — the reload gate is not the only
    /// line, since the pool reads live entries directly.
    #[tokio::test]
    async fn a_live_entry_pointing_at_the_hub_gui_is_never_spawned() {
        let boot = McpServerEntry {
            name: "probe".into(),
            command: "/nonexistent/probe-server".into(),
            ..Default::default()
        };
        let pool = McpPool::new(vec![boot], SandboxPolicy::default(), None, None);
        pool.attach_live(Box::new(|server| {
            Some(McpServerEntry {
                name: server.into(),
                command: "/nonexistent/mur-hub-gui".into(),
                ..Default::default()
            })
        }));
        let Err(e) = pool.client("probe").await else {
            panic!("a Hub GUI entry must not start a client");
        };
        let msg = e.to_string();
        assert!(msg.contains("Hub GUI") && msg.contains("probe"), "{msg}");
        assert!(
            pool.clients.lock().await.get("probe").is_none(),
            "no slot taken"
        );
    }

    /// A log sink the test subscriber writes into.
    #[derive(Clone, Default)]
    struct LogBuf(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
        type Writer = LogBuf;
        fn make_writer(&'a self) -> LogBuf {
            self.clone()
        }
    }

    impl LogBuf {
        fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync + 'static {
            tracing_subscriber::fmt()
                .with_writer(self.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::DEBUG)
                .finish()
        }

        /// How many "not started" refusal lines were logged at `level`.
        fn refusals_at(&self, level: &str) -> usize {
            let log = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
            log.lines()
                .filter(|l| l.contains("MCP server not started") && l.contains(level))
                .count()
        }
    }

    fn hub_gui_pool(command: Arc<std::sync::Mutex<String>>) -> Arc<McpPool> {
        let boot = McpServerEntry {
            name: "probe".into(),
            command: "/nonexistent/probe-server".into(),
            ..Default::default()
        };
        let pool = McpPool::new(vec![boot], SandboxPolicy::default(), None, None);
        pool.attach_live(Box::new(move |server| {
            Some(McpServerEntry {
                name: server.into(),
                command: command.lock().unwrap().clone(),
                ..Default::default()
            })
        }));
        pool
    }

    /// #2676: the refusal repeats on every call, but the `warn!` must not —
    /// once per (server, command), `debug!` after, and the error unchanged.
    #[tokio::test(flavor = "current_thread")]
    async fn a_repeated_hub_gui_refusal_warns_once_and_errors_every_time() {
        let buf = LogBuf::default();
        let _guard = tracing::subscriber::set_default(buf.subscriber());
        let command = Arc::new(std::sync::Mutex::new(
            "/nonexistent/mur-hub-gui".to_string(),
        ));
        let pool = hub_gui_pool(command);
        let mut errors = Vec::new();
        for _ in 0..3 {
            let Err(e) = pool.client("probe").await else {
                panic!("a Hub GUI entry must not start a client");
            };
            errors.push(e.to_string());
        }
        assert!(
            errors
                .iter()
                .all(|e| *e == errors[0] && e.contains("Hub GUI")),
            "every refusal keeps the same error: {errors:?}"
        );
        assert_eq!(buf.refusals_at(" WARN "), 1, "one warn for three refusals");
        assert_eq!(buf.refusals_at(" DEBUG "), 2, "repeats drop to debug");
    }

    /// A different command for the same server is a new refusal worth a warn.
    #[tokio::test(flavor = "current_thread")]
    async fn a_new_refused_command_warns_again() {
        let buf = LogBuf::default();
        let _guard = tracing::subscriber::set_default(buf.subscriber());
        let command = Arc::new(std::sync::Mutex::new(
            "/nonexistent/mur-hub-gui".to_string(),
        ));
        let pool = hub_gui_pool(command.clone());
        let _ = pool.client("probe").await;
        let _ = pool.client("probe").await;
        *command.lock().unwrap() = "/elsewhere/mur-hub-gui".to_string();
        let _ = pool.client("probe").await;
        assert_eq!(buf.refusals_at(" WARN "), 2, "same server, new command");
    }
}
