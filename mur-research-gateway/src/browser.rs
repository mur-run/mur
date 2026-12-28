// mur-research-gateway/src/browser.rs
//
// Escalation tiers 2 (Lightpanda or Obscura) and 3 (Chrome), plus `preflight`.
// Chrome is the Chromium `mur browser` installs, driven directly (see
// `chromium`); the `agent-browser` wrapper is used only when it is configured
// or when that Chromium is not installed.
// `search` now rides the tier-1 HTTP path (see `fetcher::search_tier1`) — no
// browser subprocess involved.
//
// LOAD-BEARING: an `agent-browser` subprocess opens its own connections, which
// the egress proxy cannot observe. Therefore `deny_hosts` + the SSRF guard MUST be enforced here, in gateway
// code, BEFORE spawning agent-browser — never delegate that to the proxy.

use crate::fetcher::{self, FetchError, FetchResult};
use crate::net_guard::GuardReject;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

#[cfg(unix)]
mod chromium;
#[cfg(unix)]
mod inline_scripts;

/// Which subprocess renders JS pages for tier-2/3 `fetch`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum RenderEngine {
    /// `agent-browser` (Lightpanda tier-2 / Chrome tier-3) — current default.
    #[default]
    AgentBrowser,
    /// `obscura` — self-contained embedded-V8 engine; renders under the kernel
    /// sandbox and routes egress through `--proxy` (spike 2026-07-10).
    Obscura,
    /// Native `lightpanda fetch` driven directly (NOT via `agent-browser`).
    /// Renders JS under the kernel sandbox and routes egress through our
    /// loopback proxy via `--http-proxy` Basic auth on the CONNECT — faster
    /// than obscura and with more content than the agent-browser-wrapped path,
    /// which was returning empty title-only stubs (verified 2026-07-11).
    Lightpanda,
}

pub struct BrowserCfg {
    pub agent_browser_bin: String,
    pub lightpanda_path: Option<String>,
    pub chrome_stealth_args: String, // comma-separated; empty = none
    pub render_engine: RenderEngine,
    /// Path to the `obscura` binary; the sibling `obscura-worker` must live
    /// beside it. Only consulted when `render_engine == Obscura`.
    pub obscura_path: Option<String>,
    /// The headless Chromium `mur browser` installed, if any: the Chrome tier
    /// behind native Lightpanda.
    pub chromium_path: Option<String>,
}

#[derive(Debug, PartialEq)]
pub enum Preflight {
    Full,
    LightpandaMissing,
    AgentBrowserTooOld(String),
    AgentBrowserMissing,
    /// `render_engine == Obscura` but `obscura_path` is unset, doesn't exist,
    /// or its sibling `obscura-worker` binary is missing from the same
    /// directory. Both binaries are required (spike Layer-2).
    ObscuraMissing,
}

/// Build the agent-browser argv for a single fetch. Pure → unit-testable.
///
/// lightpanda tier: `--engine lightpanda --executable-path PATH --args ""`
/// (MANDATORY: stealth args must never reach lightpanda — it errors out on
/// them, verified `gotcha_agent_browser_lightpanda_engine_dead`).
/// chrome tier: `--engine chrome` + stealth args.
pub fn build_fetch_argv(url: &str, cfg: &BrowserCfg, want_chrome: bool) -> Vec<String> {
    let mut a = Vec::new();
    if want_chrome || cfg.lightpanda_path.is_none() {
        a.push("--engine".into());
        a.push("chrome".into());
        // Chrome launch flags MUST go through agent-browser's `--args`
        // (comma/newline separated), NOT as bare argv entries: a bare
        // `--no-sandbox` is parsed as an agent-browser subcommand and fails
        // with "Unknown command: --no-sandbox" (see `agent-browser --help`).
        // `chrome_stealth_args` is already the comma-separated form `--args`
        // expects, so forward it verbatim as a single value.
        let stealth = cfg.chrome_stealth_args.trim();
        if !stealth.is_empty() {
            a.push("--args".into());
            a.push(stealth.to_string());
        }
    } else {
        a.push("--engine".into());
        a.push("lightpanda".into());
        a.push("--executable-path".into());
        a.push(cfg.lightpanda_path.clone().unwrap());
        a.push("--args".into());
        a.push(String::new()); // MANDATORY empty — see module doc
    }
    a.push("--session".into());
    a.push(session_id(url)); // per-fetch isolation: no shared cookie jars
    a.push("--json".into());
    // `batch` is what makes this two commands. `open <url> snapshot` is one
    // `open` whose trailing word is ignored: it exits 0 having printed only
    // the title and URL.
    a.push("batch".into());
    a.push("--bail".into());
    a.push(format!("open {}", batch_quote(url)));
    a.push("get text body".into());
    a.push(format!("eval {}", batch_quote(HTTP_STATUS_JS)));
    a
}

/// `agent-browser` does not report the HTTP status, so ask the page. Written
/// not to throw: 0 means "unknown" (older Chrome, or a non-HTTP document).
const HTTP_STATUS_JS: &str = "performance.getEntriesByType('navigation')[0]?.responseStatus||0";

/// Escape one word for `batch`, which splits each command string the way a
/// shell would. A normalized URL can still carry a quote or a backslash.
fn batch_quote(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    for c in word.chars() {
        if matches!(c, '\\' | '\'' | '"' | ' ') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Build the `obscura fetch` argv. `--dump markdown` yields cleaner text than
/// the tier-1 tag-strip (spike Q3b). `proxy` (the gateway's own HTTP_PROXY
/// credential, `http://<token>:@host:port`) becomes `--proxy` so obscura's
/// egress goes through the loopback egress proxy (spike Q2). Pure →
/// unit-testable, no env/subprocess.
fn build_obscura_argv(url: &str, proxy: Option<&str>, timeout: Duration) -> Vec<String> {
    let mut a = vec![
        "fetch".to_string(),
        url.to_string(),
        "--dump".to_string(),
        "markdown".to_string(),
        "--timeout".to_string(),
        timeout.as_secs().to_string(),
    ];
    if let Some(p) = proxy {
        a.push("--proxy".to_string());
        a.push(p.to_string());
    }
    a
}

/// Makes Lightpanda exit [`LIGHTPANDA_HTTP_ERROR_EXIT`] on an HTTP status of
/// 400 or above. Without it a 403 block page exits 0 and reads as page text.
/// Added in 0.4.0; see [`rejects_fail_flag`] for older builds.
const LIGHTPANDA_FAIL_FLAG: &str = "--fail-on-http-error";
const LIGHTPANDA_HTTP_ERROR_EXIT: i32 = 22;

/// Build the native `lightpanda fetch` argv (drives lightpanda directly, NOT
/// via agent-browser). `--dump markdown` for clean text; `--http-proxy`
/// carries the gateway's HTTP_PROXY credential (`http://<token>:x@host:port`)
/// so lightpanda sends Basic auth on the CONNECT — our egress proxy accepts
/// it (verified 2026-07-11). No `--block-private-networks` (it blocks the
/// loopback proxy; SSRF is enforced by screen_url_blocking). Pure.
fn build_lightpanda_argv(url: &str, proxy: Option<&str>, timeout: Duration) -> Vec<String> {
    let mut a = vec![
        "fetch".to_string(),
        url.to_string(),
        "--dump".to_string(),
        "markdown".to_string(),
        "--http-timeout".to_string(),
        timeout.as_millis().to_string(),
        LIGHTPANDA_FAIL_FLAG.to_string(),
    ];
    if let Some(p) = proxy {
        a.push("--http-proxy".to_string());
        a.push(p.to_string());
    }
    a
}

/// Read the gateway's own HTTP_PROXY or HTTPS_PROXY environment variable and
/// forward it to obscura's `--proxy` flag. The runtime sets
/// `HTTP_PROXY=http://<token>:x@127.0.0.1:<port>` on this child (see
/// mur-agent-runtime `proxy_env_for`); obscura does NOT honor the env var
/// itself, so we translate it into its `--proxy` flag. Absent (dev/unsandboxed)
/// → no proxy, direct connect.
fn render_proxy_flag() -> Option<String> {
    std::env::var("HTTP_PROXY")
        .ok()
        .or_else(|| std::env::var("HTTPS_PROXY").ok())
        .filter(|s| !s.is_empty())
}

/// Per-FETCH unique session id so even two concurrent fetches of the SAME url
/// get distinct cookie jars (Global Constraint: per-fetch isolation). The
/// URL's FNV-1a hash keeps ids meaningful/greppable; a process-wide atomic
/// counter guarantees uniqueness across calls (NOT random/time — deterministic
/// within a run, collision-free). FNV-1a keeps the hash fast and filesystem-safe.
fn session_id(url: &str) -> String {
    let mut h: u64 = 1469598103934665603;
    for b in url.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("rg-{h:016x}-{seq:016x}")
}

/// Monotonic per-fetch counter mixed into every `session_id` — see its doc.
static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);

/// Production preflight: shells out to `agent-browser --version` and combines
/// the result with `cfg` via `preflight_from_versions`. NOT exercised by unit
/// tests (those call `preflight_from_versions` directly with fixed inputs) —
/// this is the only function in the module that touches a real subprocess.
pub fn preflight(cfg: &BrowserCfg) -> Preflight {
    // obscura is a different binary from agent-browser; short-circuit before
    // the agent-browser --version probe so the obscura engine never invokes
    // (or requires) agent-browser at all.
    if cfg.render_engine == RenderEngine::Obscura {
        return obscura_preflight(cfg);
    }
    // Native lightpanda is a different binary from agent-browser too — same
    // short-circuit rationale as obscura above: never invoke (or require)
    // agent-browser for this engine.
    if cfg.render_engine == RenderEngine::Lightpanda {
        return lightpanda_preflight(cfg);
    }
    let output = std::process::Command::new(&cfg.agent_browser_bin)
        .arg("--version")
        .output();
    match output {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            preflight_from_versions(true, parse_version(&stdout).as_deref(), cfg)
        }
        // Ran but reported failure (e.g. unrecognized flag on a very old
        // build) — present but version unknown; treat conservatively as too
        // old rather than silently Full.
        Ok(_) => Preflight::AgentBrowserTooOld("unknown".into()),
        Err(_) => Preflight::AgentBrowserMissing,
    }
}

/// Pure, unit-testable check for the obscura engine: both `obscura_path` and
/// its sibling `obscura-worker` (same directory) must exist on disk. Spike
/// Layer-2 found BOTH binaries are required at runtime, so a missing worker
/// is treated the same as a missing obscura binary — fail closed.
fn obscura_preflight(cfg: &BrowserCfg) -> Preflight {
    let Some(path) = cfg.obscura_path.as_deref() else {
        return Preflight::ObscuraMissing;
    };
    let obscura = std::path::Path::new(path);
    let Some(parent) = obscura.parent() else {
        return Preflight::ObscuraMissing;
    };
    let worker = parent.join("obscura-worker");
    if obscura.exists() && worker.exists() {
        Preflight::Full
    } else {
        Preflight::ObscuraMissing
    }
}

/// Preflight for the native `Lightpanda` render engine: `lightpanda_path`
/// must be set and exist on disk (single binary, no sibling worker — unlike
/// obscura). Never probes agent-browser for this engine.
fn lightpanda_preflight(cfg: &BrowserCfg) -> Preflight {
    match cfg.lightpanda_path.as_deref() {
        Some(path) if std::path::Path::new(path).exists() => Preflight::Full,
        _ => Preflight::LightpandaMissing,
    }
}

/// Pull the first whitespace-separated token that looks like a version
/// (`0.31.1`, `v0.31.1`) out of `agent-browser --version` output.
fn parse_version(s: &str) -> Option<String> {
    s.split_whitespace()
        .find(|t| {
            let t = t.trim_start_matches('v');
            t.chars().next().is_some_and(|c| c.is_ascii_digit()) && t.contains('.')
        })
        .map(|t| t.trim_start_matches('v').to_string())
}

pub fn preflight_from_versions(
    ab_present: bool,
    ab_version: Option<&str>,
    cfg: &BrowserCfg,
) -> Preflight {
    if !ab_present {
        return Preflight::AgentBrowserMissing;
    }
    // ab present but version unparseable → treat as too-old, never fall through
    // to Full. Silently proceeding as Full on an unknown version is forbidden
    // (brief: "never silently proceed as Full").
    match ab_version {
        Some(v) if !version_ge(v, MIN_AGENT_BROWSER.0, MIN_AGENT_BROWSER.1) => {
            return Preflight::AgentBrowserTooOld(v.into());
        }
        Some(_) => {}
        None => return Preflight::AgentBrowserTooOld("unknown".into()),
    }
    if cfg.lightpanda_path.is_none() {
        return Preflight::LightpandaMissing;
    }
    Preflight::Full
}

/// Oldest `agent-browser` (major, minor) the argv in [`build_fetch_argv`]
/// is accepted by.
const MIN_AGENT_BROWSER: (u32, u32) = (0, 28);

fn version_ge(v: &str, maj: u32, min: u32) -> bool {
    let mut it = v.trim_start_matches('v').split('.');
    let a: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let b: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    a > maj || (a == maj && b >= min)
}

/// Why a spawn failed, in terms the operator can act on.
///
/// `PermissionDenied` here is almost never file permissions — it is the agent's
/// kernel sandbox refusing an exec that is not on its allowlist. The raw
/// `Operation not permitted (os error 1)` reads like a broken install and sent
/// a real investigation looking at the binary instead of at the policy, so the
/// denial names itself and the grant that lifts it.
fn spawn_error_message(bin: &str, e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        return format!(
            "spawn {bin}: refused by the agent's sandbox (exec allowlist). Rendered fetch \
             needs that binary granted at provision time — re-run `mur deep-research setup` \
             and answer 'yes' to the research browser, or add its ABSOLUTE path to the \
             agent's entitlements.processes.spawn.allowed. Plain `fetch` still works."
        );
    }
    format!("spawn {bin}: {e}")
}

/// How long an `agent-browser` daemon may sit idle before it exits on its own.
/// Backstop for the explicit `close`: some versions otherwise never exit, so a
/// missed close would leave a browser running for good.
const AGENT_BROWSER_IDLE_MS: &str = "60000";

/// Budget for `agent-browser --version` and for closing a session.
const AGENT_BROWSER_HOUSEKEEPING: Duration = Duration::from_secs(10);

/// Spawn `bin` with `argv` and collect its output, bounded by `timeout`. The
/// child never inherits stdin: that is the gateway's own JSON-RPC stream.
async fn run_browser(
    bin: &str,
    argv: &[String],
    timeout: Duration,
) -> Result<std::process::Output, FetchError> {
    let fut = tokio::process::Command::new(bin)
        .args(argv)
        .env("AGENT_BROWSER_IDLE_TIMEOUT_MS", AGENT_BROWSER_IDLE_MS)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| FetchError::Http(format!("{bin} timed out")))?
        .map_err(|e| FetchError::Http(spawn_error_message(bin, &e)))?;
    // TODO(Phase 3): stream stdout to cap before full buffering.
    if out.stdout.len() > fetcher::MAX_BODY_BYTES {
        return Err(FetchError::TooLarge);
    }
    Ok(out)
}

/// Run a native engine (`lightpanda` / `obscura`), whose stdout is the page.
async fn run_native(bin: &str, argv: &[String], timeout: Duration) -> Result<String, FetchError> {
    let mut out = run_browser(bin, argv, timeout).await?;
    if rejects_fail_flag(argv, &out) {
        let argv: Vec<String> = argv
            .iter()
            .filter(|a| *a != LIGHTPANDA_FAIL_FLAG)
            .cloned()
            .collect();
        out = run_browser(bin, &argv, timeout).await?;
    }
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    if argv.iter().any(|a| a == LIGHTPANDA_FAIL_FLAG)
        && out.status.code() == Some(LIGHTPANDA_HTTP_ERROR_EXIT)
    {
        return Err(FetchError::Http(
            "the site answered with an HTTP error status (400 or above)".into(),
        ));
    }
    Err(FetchError::Http(
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

/// Did this Lightpanda refuse to start because it predates
/// [`LIGHTPANDA_FAIL_FLAG`]? It exits during argument parsing, before any
/// request, so running it again without the flag is safe.
fn rejects_fail_flag(argv: &[String], out: &std::process::Output) -> bool {
    if out.status.success() || !argv.iter().any(|a| a == LIGHTPANDA_FAIL_FLAG) {
        return false;
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    stderr.contains("unknown argument") || stderr.contains("UnknownOption")
}

/// Drive one page through `agent-browser` and return its title and text.
async fn run_agent_browser(
    bin: &str,
    argv: &[String],
    timeout: Duration,
) -> Result<(Option<String>, String), FetchError> {
    let version = run_browser(bin, &["--version".into()], AGENT_BROWSER_HOUSEKEEPING).await?;
    let version = parse_version(&String::from_utf8_lossy(&version.stdout));
    if let Some(msg) = too_old_message(version.as_deref()) {
        return Err(FetchError::Http(msg));
    }
    let result = run_browser(bin, argv, timeout).await;
    // Every fetch opens its own session, and the browser behind it outlives
    // this command. Close it whatever happened, without making the caller wait.
    if let Some(session) = argv.windows(2).find(|w| w[0] == "--session") {
        let (bin, mut close) = (bin.to_string(), session.to_vec());
        close.push("close".into());
        tokio::spawn(async move { run_browser(&bin, &close, AGENT_BROWSER_HOUSEKEEPING).await });
    }
    let out = result?;
    parse_batch_output(
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
    )
    .map_err(FetchError::Http)
}

/// Why this `agent-browser` cannot be used, or `None` when it can. An
/// unreadable version counts as too old, matching `preflight_from_versions`.
fn too_old_message(version: Option<&str>) -> Option<String> {
    let (major, minor) = MIN_AGENT_BROWSER;
    if version.is_some_and(|v| version_ge(v, major, minor)) {
        return None;
    }
    Some(format!(
        "agent-browser {} is too old for the Chrome fallback (needs {major}.{minor} or newer). \
         Upgrade it with `npm i -g agent-browser@latest`, then `agent-browser install`.",
        version.unwrap_or("(unknown version)")
    ))
}

/// Read `batch --json` output: an array with one record per command, or a
/// single error object when the browser failed to launch. Under `--json`
/// errors are reported on stdout, so the exit code alone says too little.
fn parse_batch_output(stdout: &str, stderr: &str) -> Result<(Option<String>, String), String> {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(stdout.trim()) else {
        let detail = [stderr, stdout].into_iter().find(|s| !s.trim().is_empty());
        return Err(match detail {
            Some(d) => format!("agent-browser: {}", d.trim()),
            None => "agent-browser printed nothing".to_string(),
        });
    };
    let single = std::slice::from_ref(&json);
    let records = json.as_array().map_or(single, Vec::as_slice);
    if let Some(failed) = records.iter().find(|r| r["success"] != true) {
        let why = failed["error"].as_str().unwrap_or("unknown error");
        return Err(format!("agent-browser: {why}"));
    }
    let field = |name: &str| records.iter().find_map(|r| r["result"][name].as_str());
    let status = records.iter().find_map(|r| r["result"]["result"].as_u64());
    if let Some(status) = status.filter(|s| *s >= 400) {
        return Err(format!("the site answered Chrome with HTTP {status}"));
    }
    let text = field("text").ok_or("agent-browser returned no page text")?;
    let title = field("title").filter(|t| !t.is_empty());
    Ok((title.map(str::to_string), text.to_string()))
}

/// Is the `agent-browser` wrapper resolvable as an executable?
///
/// Used to decide whether the native-lightpanda engine has a Chrome tier to
/// escalate INTO (#1473). An absolute/relative path is checked on disk; a bare
/// command name is resolved against the augmented PATH — the same resolution
/// the spawn itself will use, so this never says yes to a binary the spawn
/// cannot find. Existence only, like the other preflights: a broken
/// agent-browser still counts as present and fails loudly at spawn.
pub fn agent_browser_available(cfg: &BrowserCfg) -> bool {
    let bin = cfg.agent_browser_bin.trim();
    if bin.is_empty() {
        return false;
    }
    if bin.contains(std::path::MAIN_SEPARATOR) {
        return std::path::Path::new(bin).exists();
    }
    mur_common::exec::resolve_command(bin).is_ok()
}

/// Decide (binary, argv, tier) for a render, dispatching on the engine. Pure
/// (proxy passed in) → unit-testable without spawning. obscura is a single
/// engine, so `want_chrome` is ignored and its tier is always 2. Native
/// lightpanda is tier 2 normally, but under `want_chrome` it escalates by
/// handing the retry to the agent-browser wrapper's chrome tier (#1473). That
/// arm is reached only without an installed Chromium: `fetch_rendered` drives
/// that one itself. The agent-browser path keeps the
/// lightpanda(2)/chrome(3) split.
fn plan_render(
    url: &str,
    cfg: &BrowserCfg,
    want_chrome: bool,
    proxy: Option<&str>,
    timeout: Duration,
) -> (String, Vec<String>, u8) {
    match cfg.render_engine {
        RenderEngine::Obscura => {
            let bin = cfg
                .obscura_path
                .clone()
                .unwrap_or_else(|| "obscura".to_string());
            (bin, build_obscura_argv(url, proxy, timeout), 2)
        }
        // Native lightpanda is tier 2. On escalation (`want_chrome`) we cannot
        // re-run lightpanda — that is the engine that just failed — so hand the
        // retry to the agent-browser wrapper's chrome tier. The server only
        // sets `want_chrome` for this engine when agent-browser is actually
        // present (`render_can_escalate`), so the bin is safe to use here.
        RenderEngine::Lightpanda if want_chrome => (
            cfg.agent_browser_bin.clone(),
            build_fetch_argv(url, cfg, true),
            3,
        ),
        RenderEngine::Lightpanda => {
            let bin = cfg
                .lightpanda_path
                .clone()
                .unwrap_or_else(|| "lightpanda".to_string());
            (bin, build_lightpanda_argv(url, proxy, timeout), 2)
        }
        RenderEngine::AgentBrowser => {
            let tier = if want_chrome || cfg.lightpanda_path.is_none() {
                3
            } else {
                2
            };
            (
                cfg.agent_browser_bin.clone(),
                build_fetch_argv(url, cfg, want_chrome),
                tier,
            )
        }
    }
}

/// Fetch a JS-rendered page. Pre-spawn SSRF/deny screen (proxy can't see the
/// browser's connections — spec §5), then drive the configured render engine
/// (agent-browser, obscura, or native lightpanda — see `plan_render`) under
/// `timeout`.
pub async fn fetch_rendered(
    url: &str,
    deny: &[String],
    cfg: &BrowserCfg,
    want_chrome: bool,
    timeout: Duration,
) -> Result<FetchResult, FetchError> {
    let screened = fetcher::screen_url_blocking(url, deny)
        .await
        .map_err(FetchError::Guard)?;
    let proxy = render_proxy_flag();
    if want_chrome && cfg.render_engine == RenderEngine::Lightpanda {
        #[cfg(unix)]
        if let Some(exe) = &cfg.chromium_path {
            return fetch_with_chromium(exe, &screened, deny, cfg, proxy.as_deref(), timeout).await;
        }
        if !agent_browser_available(cfg) {
            return Err(FetchError::Http(
                "Chrome is not installed. `mur browser setup` installs it; then run \
                 `mur deep-research setup` to let the workers use it."
                    .into(),
            ));
        }
    }
    let (bin, argv, tier) = plan_render(
        screened.as_str(),
        cfg,
        want_chrome,
        proxy.as_deref(),
        timeout,
    );
    // Only the agent-browser wrapper is ever asked for a `--session`.
    let (title, text) = if argv.iter().any(|a| a == "--session") {
        run_agent_browser(&bin, &argv, timeout).await?
    } else {
        (None, run_native(&bin, &argv, timeout).await?)
    };
    Ok(FetchResult {
        url: screened.to_string(),
        status: 200,
        title,
        text,
        tier,
    })
}

#[cfg(unix)]
async fn fetch_with_chromium(
    exe: &str,
    url: &url::Url,
    deny: &[String],
    cfg: &BrowserCfg,
    proxy: Option<&str>,
    timeout: Duration,
) -> Result<FetchResult, FetchError> {
    let screen = RequestScreen::new(deny);
    let page = chromium::render(
        exe,
        url.as_str(),
        proxy,
        &cfg.chrome_stealth_args,
        timeout,
        async |requested: &str| screen.allows(requested).await,
    )
    .await?;
    Ok(FetchResult {
        url: url.to_string(),
        status: 200,
        title: page.title,
        text: page.text,
        tier: 3,
    })
}

/// Applies the SSRF guard to every request a page makes. One page asks the
/// same few hosts over and over, so each verdict is remembered.
#[cfg_attr(not(unix), allow(dead_code))]
struct RequestScreen<'a> {
    deny: &'a [String],
    seen: Mutex<HashMap<String, bool>>,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl<'a> RequestScreen<'a> {
    fn new(deny: &'a [String]) -> Self {
        Self {
            deny,
            seen: Mutex::default(),
        }
    }

    async fn allows(&self, raw: &str) -> bool {
        let Ok(url) = url::Url::parse(raw) else {
            return false;
        };
        // Built by the page itself; nothing leaves the browser.
        if matches!(url.scheme(), "data" | "blob") {
            return true;
        }
        let origin = url.origin().ascii_serialization();
        let known = self.seen.lock().ok().and_then(|s| s.get(&origin).copied());
        if let Some(verdict) = known {
            return verdict;
        }
        let verdict = fetcher::screen_url_blocking(raw, self.deny).await;
        let allowed = verdict.is_ok();
        // A failed lookup may be momentary; the other verdicts are not.
        if verdict.as_ref().err() != Some(&GuardReject::Unresolvable)
            && let Ok(mut seen) = self.seen.lock()
        {
            seen.insert(origin, allowed);
        }
        allowed
    }
}

#[cfg(test)]
mod tests;
