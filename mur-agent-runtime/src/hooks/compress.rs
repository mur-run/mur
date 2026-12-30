//! `CompressHook` — size-gated auto-compression of agent tool outputs (Surface 2).
//!
//! Mirrors `B0SafetyHook::post_tool_use`: returns a `PostToolUsePatch.replace_output`
//! so the supervisor rewrites `ToolResult.output` before it is recorded / shown to
//! the agent. The patch is consumed by `TaskRunner::apply_post_tool_use` in the
//! agentic loop (same path as B0 rule 8), so the end-to-end offload is now effective.

use std::path::PathBuf;
use std::sync::Arc;

use mur_common::agent::AgentProfile;

use tokio_util::sync::CancellationToken;

use mur_compress::{CompressConfig, CompressEngine, RetrievalRoute};

use crate::hooks::builder::RetrieveRoutes;
use crate::hooks::{Hook, HookCtx, HookError, PostToolUsePatch, ToolCall, ToolResult};
use mur_common::mcp_naming::is_wire_name_of;

/// Tools whose output must never be offloaded to a hash placeholder — the
/// runtime-side twin of `AUTO_COMPRESS_SKIP` in `mur-mcp-server/src/tools.rs`.
///
/// * `read_file` — the model asked to SEE those bytes. Compressing the result
///   is the "AI can't read large files" bug: every big file collapses to a
///   three-line stub and the model is forced into dozens of 20–60-line
///   `offset`/`limit` windows (or a retrieve round-trip) to read it at all.
///   The tool already caps itself at `MAX_RETURN_BYTES`.
/// * `mur_retrieve` (any MCP prefix) — its whole job is to return the original;
///   re-compressing it is a loop.
/// * `mur_compress` / `mur_compress_stats` / `mur_job_status` — mirror the MCP
///   surface so behaviour is the same whichever door the tool came through.
const AUTO_COMPRESS_SKIP: &[&str] = &[
    "read_file",
    "mur_compress",
    "mur_retrieve",
    "mur_compress_stats",
    "mur_job_status",
];

/// True when `tool_name` (bare or `mcp__<server>__<tool>` wire form) is exempt.
fn is_exempt(tool_name: &str) -> bool {
    let bare = tool_name.rsplit("__").next().unwrap_or(tool_name);
    AUTO_COMPRESS_SKIP.contains(&tool_name) || AUTO_COMPRESS_SKIP.contains(&bare)
}

/// The profile as of this call. In production this is `LiveProfile::current`,
/// so a hot-reloaded `compress_exempt_tools` edit applies on the next call.
pub type ProfileSource = Arc<dyn Fn() -> Arc<AgentProfile> + Send + Sync>;

/// Auto-compresses oversized tool outputs for MUR's own spawned agents.
pub struct CompressHook {
    /// CCR store dir: the agent's own `<agent_home>/compress`.
    dir: PathBuf,
    /// Loaded compression config (carries the `auto` gates).
    cfg: CompressConfig,
    /// How the agent opens an offload. `None` (the default) trusts the
    /// caller: [`super::builder::build_chain`] only wires the hook for an
    /// agent with a route.
    routes: Option<RetrieveRoutes>,
    profile: ProfileSource,
}

impl CompressHook {
    pub fn new(dir: PathBuf, cfg: CompressConfig, profile: ProfileSource) -> Self {
        Self {
            dir,
            cfg,
            routes: None,
            profile,
        }
    }

    /// Offload only when this turn can open the offload again.
    pub fn with_routes(mut self, routes: RetrieveRoutes) -> Self {
        self.routes = Some(routes);
        self
    }

    /// Lower the size gate for a model whose context window is small enough
    /// that one full-size output would crowd it. `None` = unknown, no change.
    pub fn with_context_window(mut self, context_window: Option<u64>) -> Self {
        self.cfg.auto.min_tokens = self.cfg.auto.min_tokens_for(context_window);
        self
    }

    /// Can the model reach the stub's retrieval route from this turn? Asked
    /// of this batch's cwd and PATH ([`RetrieveRoutes::reachable_from`]).
    fn turn_can_retrieve(&self, ctx: &HookCtx) -> bool {
        self.routes.as_ref().is_none_or(|routes| {
            routes.reachable_from(ctx.cwd.as_deref(), ctx.bash_path.as_deref())
        })
    }

    /// What the stub should name. With a retrieval tool, only the tool; an
    /// agent left with just `bash` still needs the `mur retrieve` command.
    fn note_route(&self) -> RetrievalRoute {
        match &self.routes {
            Some(r) if !r.has_mcp() => RetrievalRoute::ToolAndCli,
            _ => RetrievalRoute::ToolOnly,
        }
    }

    /// Built-in skip list, `compress.yaml` `auto.exempt_tools`, or a
    /// `compress_exempt_tools` entry on the server that owns this wire name.
    fn exempt(&self, tool: &str) -> bool {
        if is_exempt(tool) || self.cfg.auto.is_exempt(tool) {
            return true;
        }
        let servers = &(self.profile)().mcp_servers;
        servers.iter().any(|e| {
            e.compress_exempt_tools.iter().any(|t| {
                is_wire_name_of(&e.name, t, tool)
                    // Names that sanitize alike share the wire name, and which
                    // server the registry kept is unknown: all must agree.
                    && servers
                        .iter()
                        .filter(|o| is_wire_name_of(&o.name, t, tool))
                        .all(|o| o.compress_exempt_tools.contains(t))
            })
        })
    }
}

#[async_trait::async_trait]
impl Hook for CompressHook {
    fn retrieve_store(&self) -> Option<(PathBuf, CompressConfig)> {
        Some((self.dir.clone(), self.cfg.clone()))
    }

    async fn post_tool_use(
        &self,
        ctx: &HookCtx,
        call: &ToolCall,
        result: &ToolResult,
        _tok: &CancellationToken,
    ) -> Result<PostToolUsePatch, HookError> {
        if !self.cfg.auto.enabled
            || !self.cfg.auto.agent_runtime
            || self.exempt(&call.tool_name)
            || !self.turn_can_retrieve(ctx)
        {
            return Ok(PostToolUsePatch::default());
        }
        // Per-call engine (cheap; mirrors the CLI/MCP per-call pattern and keeps
        // the hook `Send + Sync` without holding a non-Sync tokenizer).
        let engine = match CompressEngine::new(&self.dir, self.cfg.clone()) {
            Ok(e) => e.with_retrieval_route(self.note_route()),
            Err(_) => return Ok(PostToolUsePatch::default()),
        };
        // A failed tool result (`ok == false`) must NEVER be offloaded to a
        // hash placeholder — doing so hides the `"tool error: ..."` behind a
        // retrieval hop and lets it be mistaken for success. Pass the error
        // signal to the guarded compressor, which passes such results through
        // unchanged and annotates any residual bulk offload with an error count.
        match mur_compress::auto_compress_value_guarded(
            &engine,
            &result.output,
            None,
            self.cfg.auto.min_tokens,
            !result.ok,
        ) {
            Some(replacement) => Ok(PostToolUsePatch {
                replace_output: Some(replacement),
            }),
            None => Ok(PostToolUsePatch::default()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::{Hook, HookCtx};
    use serde_json::json;

    fn big_output() -> serde_json::Value {
        // Well past the MIN_TOKENS_FLOOR (500 tokens) so the size gate opens.
        let body: String = (0..2_000)
            .map(|i| format!("line {i}: the quick brown fox jumps over the lazy dog\n"))
            .collect();
        json!({ "content": body })
    }

    fn hook() -> (tempfile::TempDir, CompressHook) {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = CompressConfig::default();
        cfg.auto.enabled = true;
        cfg.auto.agent_runtime = true;
        let h = CompressHook::new(dir.path().to_path_buf(), cfg, fixed(profile(vec![])));
        (dir, h)
    }

    fn profile(servers: Vec<mur_common::agent::McpServerEntry>) -> AgentProfile {
        let mut p: AgentProfile =
            serde_yaml_ng::from_str(include_str!("../../tests/fixtures/profile_minimal.yaml"))
                .unwrap();
        p.mcp_servers = servers;
        p
    }

    fn fixed(p: AgentProfile) -> ProfileSource {
        let p = Arc::new(p);
        Arc::new(move || p.clone())
    }

    fn server(name: &str, exempt: &[&str]) -> mur_common::agent::McpServerEntry {
        mur_common::agent::McpServerEntry {
            name: name.into(),
            command: "gw".into(),
            compress_exempt_tools: exempt.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    async fn fires(h: &CompressHook, tool: &str) -> Option<serde_json::Value> {
        let ctx = HookCtx::for_test_with_home(PathBuf::new(), 0);
        h.post_tool_use(&ctx, &call(tool), &result(), &CancellationToken::new())
            .await
            .unwrap()
            .replace_output
    }

    fn with(
        cfg_edit: impl FnOnce(&mut CompressConfig),
        src: ProfileSource,
    ) -> (tempfile::TempDir, CompressHook) {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = CompressConfig::default();
        cfg.auto.enabled = true;
        cfg.auto.agent_runtime = true;
        cfg_edit(&mut cfg);
        let h = CompressHook::new(dir.path().to_path_buf(), cfg, src);
        (dir, h)
    }

    #[tokio::test]
    async fn per_server_exempt_tool_is_not_compressed() {
        let (_d, h) = with(|_| {}, fixed(profile(vec![server("research", &["fetch"])])));
        assert!(fires(&h, "mcp__research__fetch").await.is_none());
    }

    #[tokio::test]
    async fn same_tool_on_other_server_is_still_compressed() {
        let (_d, h) = with(|_| {}, fixed(profile(vec![server("research", &["fetch"])])));
        assert!(fires(&h, "mcp__other__fetch").await.is_some());
    }

    #[tokio::test]
    async fn global_exempt_matches_exact_wire_name() {
        let (_d, h) = with(
            |c| c.auto.exempt_tools = vec!["mcp__research__fetch".into()],
            fixed(profile(vec![])),
        );
        assert!(fires(&h, "mcp__research__fetch").await.is_none());
        assert!(fires(&h, "mcp__research__search").await.is_some());
    }

    #[tokio::test]
    async fn names_that_sanitize_alike_do_not_share_an_exemption() {
        let both = |b: &[&str]| fixed(profile(vec![server("a/b", &["fetch"]), server("a_b", b)]));
        let (_d, h) = with(|_| {}, both(&[]));
        assert!(fires(&h, "mcp__a_b__fetch").await.is_some());
        let (_d, h) = with(|_| {}, both(&["fetch"]));
        assert!(fires(&h, "mcp__a_b__fetch").await.is_none());
    }

    #[tokio::test]
    async fn live_profile_edit_applies_on_next_call() {
        let slot = Arc::new(std::sync::Mutex::new(Arc::new(profile(vec![server(
            "research",
            &[],
        )]))));
        let s2 = slot.clone();
        let src: ProfileSource = Arc::new(move || s2.lock().unwrap().clone());
        let (_d, h) = with(|_| {}, src);
        assert!(fires(&h, "mcp__research__fetch").await.is_some());
        *slot.lock().unwrap() = Arc::new(profile(vec![server("research", &["fetch"])]));
        assert!(fires(&h, "mcp__research__fetch").await.is_none());
    }

    #[tokio::test]
    async fn no_retrieve_means_no_hash() {
        let (_d, h) = with(|_| {}, fixed(profile(vec![])));
        let h = h.with_routes(RetrieveRoutes {
            mcp_tools: Vec::new(),
            bash: None,
        });
        assert!(fires(&h, "bash").await.is_none());
    }

    #[tokio::test]
    async fn runtime_note_names_only_the_tool() {
        let (_d, h) = with(|_| {}, fixed(profile(vec![])));
        let v = fires(&h, "bash").await.expect("fires").to_string();
        assert!(v.contains("mur_retrieve"), "{v}");
        assert!(!v.contains("`mur retrieve"), "{v}");
    }

    fn call(name: &str) -> ToolCall {
        ToolCall {
            tool_name: name.into(),
            mcp_server: None,
            call_id: "c1".into(),
            input: json!({}),
        }
    }

    fn result() -> ToolResult {
        ToolResult {
            call_id: "c1".into(),
            ok: true,
            output: big_output(),
            duration_ms: 1,
        }
    }

    #[tokio::test]
    async fn read_file_output_is_never_offloaded() {
        let (_d, h) = hook();
        let ctx = HookCtx::for_test_with_home(PathBuf::new(), 0);
        let patch = h
            .post_tool_use(
                &ctx,
                &call("read_file"),
                &result(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            patch.replace_output.is_none(),
            "read_file is an explicit request to SEE the bytes; compressing it forces the model into 20-line windows"
        );
    }

    #[tokio::test]
    async fn bash_output_is_still_offloaded() {
        let (_d, h) = hook();
        let ctx = HookCtx::for_test_with_home(PathBuf::new(), 0);
        let patch = h
            .post_tool_use(&ctx, &call("bash"), &result(), &CancellationToken::new())
            .await
            .unwrap();
        assert!(
            patch.replace_output.is_some(),
            "size gate must still fire for bash"
        );
    }

    /// bash reports a non-zero exit as `ok: true` with a marker in the text, so
    /// the failed-result guard does not cover it; the marker itself must survive.
    #[tokio::test]
    async fn offloaded_bash_output_keeps_the_exit_code() {
        let (_d, h) = hook();
        let ctx = HookCtx::for_test_with_home(PathBuf::new(), 0);
        let mut r = result();
        let body = r.output["content"].as_str().unwrap().to_owned();
        r.output = json!(format!("{body}\n[exit code: 3]"));
        let patch = h
            .post_tool_use(&ctx, &call("bash"), &r, &CancellationToken::new())
            .await
            .unwrap();
        let out = patch.replace_output.expect("must offload").to_string();
        assert!(out.contains("[exit code: 3]"), "{out}");
    }

    #[tokio::test]
    async fn retrieve_output_is_never_offloaded() {
        let (_d, h) = hook();
        let ctx = HookCtx::for_test_with_home(PathBuf::new(), 0);
        let patch = h
            .post_tool_use(
                &ctx,
                &call("mcp__media__mur_retrieve"),
                &result(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            patch.replace_output.is_none(),
            "re-compressing a retrieval is a loop"
        );
    }

    /// The bash route is asked per batch: the same hook offloads where bash
    /// finds `mur` — in that cwd, on that PATH — and passes output through
    /// where it does not, or where either is unknown.
    #[tokio::test]
    async fn the_bash_route_is_judged_in_the_turns_cwd() {
        use crate::hooks::mur_route::MurCliRoute;
        let mut p = mur_common::agent::AgentProfile::default_for_tests();
        p.entitlements.processes.spawn.mode = mur_common::agent::SpawnMode::Any;
        let home = tempfile::tempdir().unwrap();
        let with_mur = tempfile::tempdir().unwrap();
        let without = tempfile::tempdir().unwrap();
        let f = with_mur.path().join(crate::hooks::mur_route::CLI);
        std::fs::write(&f, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let bash = MurCliRoute::new(&p, home.path(), std::ffi::OsStr::new(".")).unwrap();
        let (_dir, h) = hook();
        let h = h.with_routes(RetrieveRoutes {
            mcp_tools: Vec::new(),
            bash: Some(bash),
        });
        let mut ctx = HookCtx::for_test_with_home(PathBuf::new(), 0);
        let tok = CancellationToken::new();
        let dot = Some(".".to_owned());
        let elsewhere = Some(without.path().to_string_lossy().into_owned());
        // (cwd, bash's PATH this batch, offloads?)
        for (cwd, path, offloads) in [
            (Some(with_mur.path()), &dot, true),
            (Some(without.path()), &dot, false),
            (None, &dot, false),
            // #2818: a vault `PATH` without `mur` is what bash really gets.
            (Some(with_mur.path()), &elsewhere, false),
            (Some(with_mur.path()), &None, false),
        ] {
            ctx.cwd = cwd.map(PathBuf::from);
            ctx.bash_path = path.clone();
            let patch = h
                .post_tool_use(&ctx, &call("bash"), &result(), &tok)
                .await
                .unwrap();
            assert_eq!(patch.replace_output.is_some(), offloads, "{cwd:?} {path:?}");
        }
    }
}
