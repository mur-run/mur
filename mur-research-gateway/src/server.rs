// mur-research-gateway/src/server.rs
use crate::audit::{AuditRecord, audit};
use crate::browser::{self, BrowserCfg};
use crate::config::{self, GatewayConfig};
use crate::fetcher::cache::{CacheKey, FetchCache, RenderMode};
use crate::fetcher::{self, FetchError};
use crate::jsonrpc::{Request, Response};
use crate::thin::reject_thin;
use crate::tools;

/// `denied` for the SSRF guard rejection, `error` for every other `FetchError`
/// variant (Http/TooLarge) — the audit's outcome taxonomy per spec §7.2/§7.4.
fn fetch_outcome(err: &FetchError) -> &'static str {
    match err {
        FetchError::Guard(_) => "denied",
        FetchError::Http(_) | FetchError::TooLarge => "error",
    }
}

/// Escalate a rendered fetch from lightpanda (tier 2) to chrome (tier 3)?
/// Yes on an `Http` failure: spawn, timeout and non-zero exit all map here, and
/// so does a page with almost no text (see [`reject_thin`]).
/// `Guard`/`TooLarge` are tier-independent — chrome can't fix a blocked host or
/// an oversized body — so never escalate on those.
fn should_escalate_to_chrome(result: &Result<fetcher::FetchResult, FetchError>) -> bool {
    matches!(result, Err(FetchError::Http(_)))
}

/// When both tiers failed, report both: why Chrome could not help does not
/// replace why the page needed Chrome in the first place.
fn keep_first_failure(
    first: Result<fetcher::FetchResult, FetchError>,
    chrome: Result<fetcher::FetchResult, FetchError>,
) -> Result<fetcher::FetchResult, FetchError> {
    match (first, chrome) {
        (Err(FetchError::Http(first)), Err(FetchError::Http(chrome))) => Err(FetchError::Http(
            format!("{}; Chrome fallback: {}", first.trim(), chrome.trim()),
        )),
        (_, chrome) => chrome,
    }
}

/// Can this config escalate a failed tier-2 render to Chrome (tier 3)?
///
/// - `AgentBrowser`: yes, that wrapper owns the lightpanda(2)→chrome(3) split.
/// - `Lightpanda` (native): yes, when there is a Chrome to escalate to: the
///   Chromium `mur browser` installs, or else the `agent-browser` wrapper
///   (#1473). With neither on disk, stay on tier 2 rather than spawn a binary
///   that isn't there.
/// - `Obscura`: no. It is a single embedded engine, so re-rendering with
///   `want_chrome: true` would just run obscura again (a wasted spawn).
pub(crate) fn render_can_escalate(cfg: &BrowserCfg) -> bool {
    match cfg.render_engine {
        browser::RenderEngine::AgentBrowser => true,
        browser::RenderEngine::Lightpanda => {
            (cfg!(unix) && cfg.chromium_path.is_some()) || browser::agent_browser_available(cfg)
        }
        browser::RenderEngine::Obscura => false,
    }
}

fn fetch_error_response(id: Option<serde_json::Value>, verb: &str, err: FetchError) -> Response {
    match err {
        FetchError::Guard(reject) => Response::error(
            id,
            -32000,
            format!("{verb} blocked by SSRF guard: {:?}", reject),
        ),
        FetchError::Http(msg) => Response::error(id, -32001, format!("{verb} failed: {msg}")),
        FetchError::TooLarge => {
            Response::error(id, -32002, format!("{verb} response exceeded size cap"))
        }
    }
}

mod fetch;

pub struct McpServer {
    config: GatewayConfig,
    /// Pages of one read are cut from one copy (spec §4a).
    fetch_cache: FetchCache,
}

impl McpServer {
    /// Loads `GatewayConfig` ONCE (from `~/.mur/config.yaml`'s
    /// `research_gateway:` block + env overrides) and stores it for the
    /// lifetime of the server — see `config::load`.
    pub fn new() -> Self {
        let mur_home = config::mur_home_dir();
        let config = config::load(&mur_home);
        McpServer {
            fetch_cache: FetchCache::new(config.fetch_cache),
            config,
        }
    }

    /// Exposes the loaded browser config for `main`'s startup preflight, so
    /// preflight reads the SAME config the server will use — never a second,
    /// independently-loaded copy.
    pub(crate) fn browser_cfg(&self) -> &BrowserCfg {
        &self.config.browser
    }

    pub async fn handle(&mut self, request: Request) -> Response {
        match request.method.as_str() {
            "initialize" => Response::success(
                request.id,
                serde_json::json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {"tools": {}},
                    "serverInfo": {
                        "name": "mur-research-gateway",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                }),
            ),
            "tools/list" => {
                let tools: Vec<serde_json::Value> = tools::all_tools()
                    .iter()
                    .map(|t| serde_json::to_value(t).unwrap_or(serde_json::Value::Null))
                    .collect();
                Response::success(request.id, serde_json::json!({ "tools": tools }))
            }
            "tools/call" => self.handle_tool_call(request.id, request.params).await,
            "notifications/initialized" => Response {
                jsonrpc: "2.0",
                id: None,
                result: None,
                error: None,
            },
            "" => Response::error(request.id, -32700, "Parse error".to_string()),
            _ => Response::error(
                request.id,
                -32601,
                format!("Method not found: {}", request.method),
            ),
        }
    }

    async fn handle_tool_call(
        &mut self,
        id: Option<serde_json::Value>,
        params: Option<serde_json::Value>,
    ) -> Response {
        let params = match params {
            Some(p) => p,
            None => return Response::error(id, -32602, "tools/call requires params".to_string()),
        };
        let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        match name {
            tools::FETCH_TOOL => self.handle_fetch(id, args).await,
            tools::SEARCH_TOOL => self.handle_search(id, args).await,
            _ => Response::error(id, -32602, format!("Unknown tool: {}", name)),
        }
    }

    async fn handle_fetch(
        &mut self,
        id: Option<serde_json::Value>,
        args: serde_json::Value,
    ) -> Response {
        let url = match args.get("url").and_then(|v| v.as_str()) {
            Some(u) => u.to_string(),
            None => return Response::error(id, -32602, "fetch requires 'url'".to_string()),
        };
        let render = args
            .get("render")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // Caller may force tier 3 (chrome) directly, e.g. for anti-bot pages
        // known to defeat lightpanda.
        let want_chrome = args
            .get("chrome")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let (start, expect_digest) = match fetch::page_args(&args) {
            Ok(parsed) => parsed,
            Err(message) => return Response::error(id, -32602, message),
        };
        let key = CacheKey::new(&url, RenderMode::from_args(render, want_chrome));
        let config = &self.config;
        let label = std::cell::Cell::new(if render { "fetch (rendered)" } else { "fetch" });
        let fetched =
            fetch::cached_or_fetch(&mut self.fetch_cache, key, std::time::Instant::now, || {
                Self::fetch_document(config, &url, render, want_chrome, &label)
            })
            .await;
        match fetched {
            Ok((doc, from_network)) => {
                if from_network {
                    audit(AuditRecord::new("fetch", url, Some(doc.tier), "ok"));
                }
                let page = fetch::to_page(
                    doc,
                    start,
                    self.config.max_fetch_chars,
                    expect_digest.as_deref(),
                );
                Response::success(
                    id,
                    serde_json::to_value(page).unwrap_or(serde_json::Value::Null),
                )
            }
            Err(e) => {
                audit(AuditRecord::new("fetch", url, None, fetch_outcome(&e)));
                fetch_error_response(id, label.get(), e)
            }
        }
    }

    /// One network fetch of the whole document, tier logic included. `label`
    /// is set to the tier that produced an error, for the error message.
    async fn fetch_document(
        config: &GatewayConfig,
        url: &str,
        render: bool,
        want_chrome: bool,
        label: &std::cell::Cell<&'static str>,
    ) -> Result<fetcher::FetchResult, FetchError> {
        let deny = &config.deny_hosts;
        if !render {
            return fetcher::fetch_tier1(url, deny, config.timeout).await;
        }
        // Otherwise tier 2 (lightpanda) first, escalating to tier 3 (chrome)
        // when lightpanda "doesn't work" — see `should_escalate_to_chrome`.
        let cfg = &config.browser;
        let browser_timeout = config.browser_timeout;
        let result = reject_thin(
            browser::fetch_rendered(url, deny, cfg, want_chrome, browser_timeout).await,
        );
        // Escalate only when tier 2 actually ran lightpanda: with no
        // lightpanda configured the first attempt was already chrome
        // (build_fetch_argv), so retrying chrome would just waste a spawn.
        if !want_chrome
            && cfg.lightpanda_path.is_some()
            && render_can_escalate(cfg)
            && should_escalate_to_chrome(&result)
        {
            // lightpanda failed or rendered almost nothing → retry under chrome.
            label.set("fetch (tier 3)");
            let chrome =
                reject_thin(browser::fetch_rendered(url, deny, cfg, true, browser_timeout).await);
            return keep_first_failure(result, chrome);
        }
        result
    }

    async fn handle_search(
        &mut self,
        id: Option<serde_json::Value>,
        args: serde_json::Value,
    ) -> Response {
        let query = match args.get("query").and_then(|v| v.as_str()) {
            Some(q) => q.to_string(),
            None => return Response::error(id, -32602, "search requires 'query'".to_string()),
        };
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|v| v as usize)
            .unwrap_or(self.config.search_limit)
            .clamp(config::MIN_SEARCH_LIMIT, config::MAX_SEARCH_LIMIT);
        let deny = &self.config.deny_hosts;
        let timeout = self.config.timeout;
        let endpoint = &self.config.search_endpoint;
        match fetcher::search(
            &query,
            limit,
            &self.config.search_keys,
            deny,
            timeout,
            endpoint,
        )
        .await
        {
            Ok(hits) => {
                audit(AuditRecord::new("search", query, None, "ok"));
                Response::success(
                    id,
                    serde_json::to_value(hits).unwrap_or(serde_json::Value::Null),
                )
            }
            Err(e) => {
                audit(AuditRecord::new("search", query, None, fetch_outcome(&e)));
                fetch_error_response(id, "search", e)
            }
        }
    }
}

impl Default for McpServer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered(text: &str, tier: u8) -> Result<fetcher::FetchResult, FetchError> {
        Ok(fetcher::FetchResult {
            url: "https://example.com/".into(),
            status: 200,
            title: None,
            text: text.into(),
            tier,
        })
    }

    #[test]
    fn escalates_to_chrome_on_http_error_or_thin_render() {
        // Http failure (spawn/timeout/non-zero exit) → escalate.
        assert!(should_escalate_to_chrome(&Err(FetchError::Http(
            "spawn agent-browser: fail".into()
        ))));
        // lightpanda ran but rendered (almost) nothing → escalate.
        for thin in ["", "   \n  ", "Example Domain\nhttps://example.com/"] {
            assert!(should_escalate_to_chrome(&reject_thin(rendered(thin, 2))));
        }
        // lightpanda rendered real content → keep tier 2, do NOT escalate.
        assert!(!should_escalate_to_chrome(&reject_thin(rendered(
            &"real page text ".repeat(50),
            2
        ))));
        // Tier-independent rejections → never escalate (chrome can't help).
        assert!(!should_escalate_to_chrome(&Err(FetchError::TooLarge)));
        assert!(!should_escalate_to_chrome(&Err(FetchError::Guard(
            crate::net_guard::GuardReject::BadScheme
        ))));
    }

    #[test]
    fn a_failed_chrome_fallback_keeps_the_first_reason() {
        let http = |m: &str| Err(FetchError::Http(m.into()));
        match keep_first_failure(http("HTTP error status\n"), http("too old")) {
            Err(FetchError::Http(m)) => {
                assert_eq!(m, "HTTP error status; Chrome fallback: too old")
            }
            other => panic!("{other:?}"),
        }
        let ok = keep_first_failure(http("blocked"), rendered("page", 3)).unwrap();
        assert_eq!((ok.text.as_str(), ok.tier), ("page", 3));
    }

    fn browser_cfg(render_engine: crate::browser::RenderEngine) -> crate::browser::BrowserCfg {
        crate::browser::BrowserCfg {
            agent_browser_bin: "agent-browser".into(),
            lightpanda_path: None,
            chrome_stealth_args: String::new(),
            render_engine,
            obscura_path: None,
            chromium_path: None,
        }
    }

    #[test]
    fn obscura_engine_does_not_escalate_to_chrome() {
        // plan_render for obscura always yields tier 2; the server must gate the
        // tier-3 re-call on the engine being AgentBrowser.
        let ob = browser_cfg(crate::browser::RenderEngine::Obscura);
        assert!(!render_can_escalate(&ob));
        let ab = browser_cfg(crate::browser::RenderEngine::AgentBrowser);
        assert!(render_can_escalate(&ab));
    }

    #[test]
    fn native_lightpanda_escalates_to_chrome_when_agent_browser_is_present() {
        // #1473: native lightpanda is the primary tier but has no Chrome of its
        // own, so a page it fails on must retry via the agent-browser wrapper.
        // `sh` stands in for an agent-browser that resolves on PATH.
        let mut lp = browser_cfg(crate::browser::RenderEngine::Lightpanda);
        lp.agent_browser_bin = "sh".into();
        assert!(render_can_escalate(&lp));
    }

    #[cfg(unix)]
    #[test]
    fn native_lightpanda_escalates_to_an_installed_chromium_without_agent_browser() {
        let mut lp = browser_cfg(crate::browser::RenderEngine::Lightpanda);
        lp.agent_browser_bin = "/nonexistent/agent-browser".into();
        lp.chromium_path = Some("/x/chrome-headless-shell".into());
        assert!(render_can_escalate(&lp));
    }

    #[test]
    fn native_lightpanda_does_not_escalate_without_any_chrome() {
        // Nothing to escalate INTO — must stay on tier 2 rather than spawn a
        // binary that isn't installed.
        let mut lp = browser_cfg(crate::browser::RenderEngine::Lightpanda);
        lp.agent_browser_bin = "/nonexistent/agent-browser".into();
        assert!(!render_can_escalate(&lp));
    }

    fn req(method: &str, params: Option<serde_json::Value>) -> Request {
        Request {
            jsonrpc: "2.0".into(),
            id: Some(serde_json::json!(1)),
            method: method.to_string(),
            params,
        }
    }

    #[tokio::test]
    async fn fetch_call_rejects_private_target() {
        let mut server = McpServer::new();
        let resp = server
            .handle(req(
                "tools/call",
                Some(serde_json::json!({"name": "fetch", "arguments": {"url": "http://127.0.0.1:1/"}})),
            ))
            .await;
        assert!(
            resp.error.is_some(),
            "expected guard rejection, got {:?}",
            resp
        );
    }

    #[tokio::test]
    async fn fetch_call_missing_url_errors() {
        let mut server = McpServer::new();
        let resp = server
            .handle(req(
                "tools/call",
                Some(serde_json::json!({"name": "fetch", "arguments": {}})),
            ))
            .await;
        assert!(resp.error.is_some());
    }

    #[tokio::test]
    async fn unknown_tool_errors() {
        let mut server = McpServer::new();
        let resp = server
            .handle(req(
                "tools/call",
                Some(serde_json::json!({"name": "nope", "arguments": {}})),
            ))
            .await;
        assert!(resp.error.is_some());
    }
}
