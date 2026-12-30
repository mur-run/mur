use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mur_common::agent::AgentProfile;
use mur_common::companion::Formality;

use mur_common::mcp_naming::{sanitize_server, wire_name};

use super::mur_route::MurCliRoute;
use super::{
    Hook, HookChain, b0::B0SafetyHook, companion_voice::CompanionVoiceHook, ledger::LedgerHook,
    telemetry::TelemetryHook, voice_input::VoiceInputHook,
};
use crate::companion::voice::{VoiceInput, compose_with_overrides};
use crate::task_runner::effective_tool_policy;
use crate::voice::stt::{VadGate, WhisperStt};

/// Tool name `mur-mcp-server` serves the stub's retrieval route under.
const RETRIEVE_TOOL: &str = "mur_retrieve";

/// Whether `profile` has any way to read an offloaded output back: the native
/// `mur_retrieve`, the `bash`
/// builtin running `mur retrieve <hash>`, or a `mur-mcp-server` entry
/// serving `mur_retrieve` — each only when policy lets it run unattended.
///
/// The bash route also needs `mur` on bash's PATH and the sandbox to let the
/// agent exec it ([`MurCliRoute`]): an allowed `bash` whose spawn policy
/// refuses `mur` (#2317 denies it in every exec dir unless allowlisted)
/// cannot retrieve. Evaluated only when `bash` itself is open, because
/// building the policy is not free. `None` when no route exists at all.
///
/// The compression stub tells the model to call `mur_retrieve`. An agent with
/// no route (every one of them denied) cannot, so
/// offloading its page fetches strands the content behind a hash it can never
/// open. Such agents must see their tool output in full.
fn detect_routes<B>(
    profile: &AgentProfile,
    bash_route: impl FnOnce() -> Option<B>,
) -> Option<RetrieveRoutes<B>> {
    use mur_common::agent::ToolPolicy;
    let rules = &profile.entitlements.tools;
    // A route counts only if it runs without approval: an unattended agent
    // has nobody to answer an `ask`, so the hash would stay closed.
    let open = |tool: &str| effective_tool_policy(rules, tool) == ToolPolicy::Allow;
    // The wire name each eligible server's `mur_retrieve` reaches the model
    // under — the same encoding the tool registry uses, so a request's tool
    // list can be matched against it exactly (#2951 review).
    // The built-in comes first: it is registered whenever the hook is wired
    // (`retrieve_reg`) and needs no approval unless a tool rule says so.
    let mcp_tools: Vec<String> = std::iter::once(RETRIEVE_TOOL.to_string())
        .chain(
            profile
                .mcp_servers
                .iter()
                .filter(|m| is_mcp_server_bin(&m.command))
                .map(|m| wire_name(&sanitize_server(&m.name), RETRIEVE_TOOL)),
        )
        .filter(|wire| open(wire))
        .collect();
    let bash = if open("bash") { bash_route() } else { None };
    (!mcp_tools.is_empty() || bash.is_some()).then_some(RetrieveRoutes { mcp_tools, bash })
}

/// The agent's retrieval routes, with "no route at all" as an empty value
/// rather than `None` — the runtime needs the answer for every agent, not
/// only for the ones `CompressHook` is wired for. Probes the bash route
/// ([`MurCliRoute::for_agent`]), so build it once at startup.
pub(crate) fn retrieve_routes(profile: &AgentProfile, agent_home: &Path) -> RetrieveRoutes {
    detect_routes(profile, || MurCliRoute::for_agent(profile, agent_home)).unwrap_or(
        RetrieveRoutes {
            mcp_tools: Vec::new(),
            bash: None,
        },
    )
}

/// The ways an agent can open an offloaded output. `bash` still depends on
/// the turn's cwd ([`MurCliRoute::runs_from`]); the MCP route does not.
#[derive(Debug, Clone)]
pub struct RetrieveRoutes<B = MurCliRoute> {
    /// Names the model sees for each retrieval tool: the built-in
    /// `mur_retrieve` and `mcp__<sanitized server>__mur_retrieve` for eligible
    /// servers; empty means no tool route. The names let a
    /// caller check that THIS server's tool is offered, not merely a
    /// same-named one from another server.
    pub mcp_tools: Vec<String>,
    pub bash: Option<B>,
}

impl<B> RetrieveRoutes<B> {
    pub fn has_mcp(&self) -> bool {
        !self.mcp_tools.is_empty()
    }
}

impl<B: Clone> RetrieveRoutes<B> {
    /// These routes narrowed to the ones `offered` (one request's tool
    /// names) actually carries: an MCP route only through its own server's
    /// exact wire name, the bash route only if `bash` is offered.
    pub fn offered<'a>(&self, offered: impl Iterator<Item = &'a str> + Clone) -> Self {
        let mcp_tools: Vec<String> = self
            .mcp_tools
            .iter()
            .filter(|w| offered.clone().any(|o| o == w.as_str()))
            .cloned()
            .collect();
        Self {
            mcp_tools,
            bash: self
                .bash
                .clone()
                .filter(|_| offered.clone().any(|o| o == crate::tools::bash::BASH)),
        }
    }
}

impl RetrieveRoutes {
    /// [`Self::has_mcp`] means the profile declares a `mur-mcp-server` whose
    /// `mur_retrieve` no tool rule denies — not that the server connected or
    /// that this request offers the tool. A caller that knows the request's
    /// tool list must intersect with it (`TaskRunner::turn_retrievable`).
    ///
    /// Can the model open an offload from a turn running in `cwd` with
    /// `bash_path`? An MCP route always can. The bash route resolves `mur`
    /// against that cwd (relative PATH components) on that PATH; with either
    /// unknown it is not trusted. `CompressHook` and the gateway's
    /// `x-mur-retrievable` share this cwd/PATH reachability check; the
    /// gateway path additionally narrows the routes to the tools its request
    /// offers ([`Self::offered`]), so its answer can be a stricter no.
    pub fn reachable_from(&self, cwd: Option<&Path>, bash_path: Option<&str>) -> bool {
        self.has_mcp()
            || self
                .bash
                .as_ref()
                .zip(cwd.zip(bash_path))
                .is_some_and(|(bash, (cwd, path))| bash.runs_from(cwd, std::ffi::OsStr::new(path)))
    }
}

/// Whether `command` names MUR's own MCP server binary. A profile may spell it
/// with or without `.exe` on any platform, so the suffix is optional and the
/// comparison ignores case (Windows file names are case-insensitive).
fn is_mcp_server_bin(command: &str) -> bool {
    const EXE_SUFFIX: &str = ".exe";
    let bin = mur_common::exec::MCP_SERVER_BIN;
    let bare = |s: &str| -> String {
        let lower = s.to_ascii_lowercase();
        lower
            .strip_suffix(EXE_SUFFIX)
            .map(str::to_owned)
            .unwrap_or(lower)
    };
    std::path::Path::new(command)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| bare(name) == bare(bin))
}

/// Context window assumed for a local model whose registry entry names none:
/// the smallest still in common use, the same assumption the conversation
/// budget makes (`DEFAULT_CONV_BUDGET_TOKENS`).
const UNKNOWN_LOCAL_WINDOW_TOKENS: u64 = 32_000;

/// The context window the compression gate is sized for. A hosted model with
/// no recorded window stays unknown (the configured gate applies as is); a
/// local one is assumed small, because one full-size output could fill it.
fn gate_window(entry: &mur_common::model::ModelEntry) -> Option<u64> {
    entry
        .context_window
        .or_else(|| runs_on_this_machine(entry).then_some(UNKNOWN_LOCAL_WINDOW_TOKENS))
}

/// `provider` alone cannot answer this: it is the wire protocol, so an MLX or
/// LM Studio server is recorded as `provider: openai` and only `billing` or
/// `vendor` says it is local. `tier` is not consulted — it is a routing choice,
/// and a small hosted model may be routed as `local`.
fn runs_on_this_machine(entry: &mur_common::model::ModelEntry) -> bool {
    use mur_common::model::{BillingMode, provider_is_local};
    entry.billing_or_inferred() == BillingMode::Local
        || entry.vendor.as_deref().is_some_and(provider_is_local)
}

/// Build the `HookChain` for `profile`.
///
/// Mandatory tier (always present, fixed order):
///   TelemetryHook (pos 0) → B0SafetyHook (pos 1)
///
/// Optional tier (auto-wire from feature flags, overridable via `profile.hooks`):
///   LedgerHook → CompanionVoiceHook → VoiceInputHook
///
/// * `agent_home` — `~/.mur/agents/<name>/`
/// * `mur_home`   — `~/.mur/`
///
/// * `live` — where the compress hook reads per-server `compress_exempt_tools`
///   on each call (`LiveProfile::current` in production), so an edit applies
///   without a restart.
pub fn build_chain(
    profile: &AgentProfile,
    agent_home: &Path,
    mur_home: &Path,
    live: super::compress::ProfileSource,
) -> HookChain {
    let cfg = &profile.hooks;

    let mut chain: Vec<Arc<dyn Hook>> = vec![
        Arc::new(TelemetryHook::new()) as Arc<dyn Hook>,
        Arc::new(B0SafetyHook::new()),
    ];

    // Auto-compression of oversized tool outputs (Surface 2). Gated by
    // compress.yaml `auto.enabled` + `auto.agent_runtime`.
    // Offloads land in the agent's OWN store (`compress-agents/<name>`), the
    // one CCR store its sandbox grants; every other store is denied to it.
    if let Some((dir, ccfg)) =
        crate::supervisor_runner::retrieve_reg::compress_store(agent_home, mur_home)
    {
        // Wired even with no route (it then offloads nothing), because the
        // registry takes `mur_retrieve`'s store from this hook.
        let routes = retrieve_routes(profile, agent_home);
        let window = crate::supervisor::resolve_model_entry(profile)
            .ok()
            .and_then(|e| gate_window(&e));
        chain.push(Arc::new(
            super::compress::CompressHook::new(dir, ccfg, live)
                .with_routes(routes)
                .with_context_window(window),
        ));
    }

    if cfg.ledger {
        chain.push(Arc::new(LedgerHook::new()));
    }

    let want_companion_voice = cfg.companion_voice.unwrap_or(profile.companion.enabled);
    if want_companion_voice {
        let formality_str = match profile.companion.voice_overrides.formality {
            Some(Formality::Formal) => "formal",
            _ => "casual",
        };
        let extra = profile
            .companion
            .voice_overrides
            .extra_instructions
            .as_deref()
            .unwrap_or("");
        let first_memory = profile
            .companion
            .onboarding
            .first_memory
            .as_ref()
            .map(|m| m.text.as_str());
        let rendered = compose_with_overrides(
            Some(agent_home),
            Some(mur_home),
            VoiceInput {
                relationship: profile.companion.relationship.clone(),
                locale: &profile.companion.locale,
                name_for_user: &profile.display_name,
                first_memory,
                formality: formality_str,
                extra_instructions: extra,
            },
        );
        chain.push(Arc::new(CompanionVoiceHook::new(Arc::new(rendered))));
    }

    let want_voice_input = cfg.voice_input.unwrap_or(profile.voice.enabled);
    if want_voice_input {
        let model_path = mur_home.join("voices/whisper-large-v3-turbo-q5_1.bin");
        match WhisperStt::new(&model_path) {
            Ok(stt) => chain.push(Arc::new(VoiceInputHook::new(
                stt,
                VadGate::default(),
                profile.voice.input_device.clone(),
                Duration::from_secs(30),
            ))),
            Err(e) => tracing::warn!(
                model = %model_path.display(),
                error = %e,
                "VoiceInputHook skipped: whisper model not found; \
                 run `mur voice install` to download"
            ),
        }
    }

    HookChain::new(chain)
}

#[cfg(test)]
mod gate_window_tests {
    use super::{UNKNOWN_LOCAL_WINDOW_TOKENS, gate_window};
    use mur_common::model::ModelEntry;

    #[test]
    fn an_unrecorded_window_is_small_only_for_a_local_model() {
        let entry = |provider: &str, context_window| ModelEntry {
            provider: provider.into(),
            context_window,
            ..Default::default()
        };
        assert_eq!(
            gate_window(&entry("ollama", None)),
            Some(UNKNOWN_LOCAL_WINDOW_TOKENS)
        );
        assert_eq!(gate_window(&entry("ollama", Some(8_192))), Some(8_192));
        assert_eq!(gate_window(&entry("anthropic", None)), None);
    }

    #[test]
    fn a_local_server_behind_the_openai_protocol_is_still_local() {
        use mur_common::{model::BillingMode, route::RouteTier};
        let openai = || ModelEntry {
            provider: "openai".into(),
            ..Default::default()
        };
        let by_billing = ModelEntry {
            billing: Some(BillingMode::Local),
            ..openai()
        };
        let by_vendor = ModelEntry {
            vendor: Some("mlx".into()),
            ..openai()
        };
        for e in [&by_billing, &by_vendor] {
            assert_eq!(gate_window(e), Some(UNKNOWN_LOCAL_WINDOW_TOKENS));
        }
        let hosted_but_routed_local = ModelEntry {
            tier: Some(RouteTier::Local),
            vendor: Some("deepseek".into()),
            ..openai()
        };
        assert_eq!(gate_window(&hosted_but_routed_local), None);
    }
}

#[cfg(test)]
mod retrieve_tests {
    use super::detect_routes;
    use mur_common::agent::{AgentProfile, McpServerEntry, ToolPolicy, ToolRule};

    fn agent_can_retrieve(p: &AgentProfile, bash_runs: impl FnOnce() -> bool) -> bool {
        detect_routes(p, || bash_runs().then_some(())).is_some()
    }

    /// The routes the cases below probe, pre-approved.
    fn allow_routes() -> Vec<ToolRule> {
        vec![
            rule("bash", ToolPolicy::Allow),
            rule("mcp__*", ToolPolicy::Allow),
        ]
    }

    fn rule(pattern: &str, policy: ToolPolicy) -> ToolRule {
        serde_yaml_ng::from_str(&format!(
            "pattern: \"{pattern}\"\npolicy: {}\n",
            match policy {
                ToolPolicy::Allow => "allow",
                ToolPolicy::Ask => "ask",
                ToolPolicy::Deny => "deny",
            }
        ))
        .unwrap()
    }

    fn server(name: &str, command: &str) -> McpServerEntry {
        serde_yaml_ng::from_str(&format!("name: {name}\ncommand: {command}\n")).unwrap()
    }

    /// These cases are about the other routes, so the built-in one is shut.
    fn profile_without_builtin() -> AgentProfile {
        let mut p = AgentProfile::default_for_tests();
        p.entitlements.tools = vec![rule("mur_retrieve", ToolPolicy::Deny)];
        p.entitlements.tools.extend(allow_routes());
        p
    }

    /// The research worker of the deep-research fleet: one gateway, `bash`
    /// denied. The built-in `mur_retrieve` is its way back to a hash.
    #[test]
    fn a_gateway_only_worker_retrieves_through_the_builtin() {
        let mut p = AgentProfile::default_for_tests();
        p.mcp_servers = vec![server("research-gateway", "mur-research-gateway")];
        p.entitlements.tools = vec![rule("bash", ToolPolicy::Deny)];
        let routes = detect_routes::<()>(&p, || None).expect("the built-in route");
        assert_eq!(routes.mcp_tools, vec!["mur_retrieve".to_owned()]);
    }

    /// Built-in denied too: nothing can open a hash.
    #[test]
    fn a_gateway_only_worker_cannot_retrieve() {
        let mut p = profile_without_builtin();
        p.mcp_servers = vec![server("research-gateway", "mur-research-gateway")];
        p.entitlements
            .tools
            .insert(0, rule("bash", ToolPolicy::Deny));
        assert!(!agent_can_retrieve(&p, || true));
    }

    /// An `ask` route cannot be taken unattended, so it is no route.
    #[test]
    fn a_route_that_needs_approval_does_not_count() {
        for pattern in ["mur_retrieve", "*"] {
            let mut p = AgentProfile::default_for_tests();
            p.mcp_servers = vec![server("mur-tools", "mur-mcp-server")];
            p.entitlements.tools = vec![rule(pattern, ToolPolicy::Ask)];
            if pattern != "*" {
                p.entitlements
                    .tools
                    .insert(0, rule("bash", ToolPolicy::Deny));
            }
            assert!(!agent_can_retrieve(&p, || true), "{pattern}");
        }
    }

    #[test]
    fn bash_is_a_retrieval_route() {
        let p = profile_without_builtin();
        assert!(agent_can_retrieve(&p, || true));
    }

    /// `bash` is allowed but the sandbox will not exec `mur` (#2317): the
    /// bash route is closed, and with no MCP route there is none at all.
    #[test]
    fn bash_without_the_mur_cli_is_not_a_retrieval_route() {
        let mut p = profile_without_builtin();
        assert!(!agent_can_retrieve(&p, || false));
        p.mcp_servers = vec![server("research-gateway", "mur-research-gateway")];
        assert!(!agent_can_retrieve(&p, || false));
        // An MCP route still works when the CLI cannot run.
        p.mcp_servers = vec![server("mur-tools", "mur-mcp-server")];
        assert!(agent_can_retrieve(&p, || false));
    }

    /// The exec check is skipped when `bash` is denied: no policy build.
    #[test]
    fn a_denied_bash_never_asks_the_sandbox() {
        let mut p = profile_without_builtin();
        p.entitlements
            .tools
            .insert(0, rule("bash", ToolPolicy::Deny));
        assert!(!agent_can_retrieve(&p, || panic!("sandbox consulted")));
    }

    #[test]
    fn a_first_party_mcp_server_is_a_retrieval_route() {
        let mut p = profile_without_builtin();
        p.entitlements
            .tools
            .insert(0, rule("bash", ToolPolicy::Deny));
        p.mcp_servers = vec![server(
            "mur-tools",
            &format!(
                "/home/x/.mur/mcp-servers/{}",
                mur_common::exec::MCP_SERVER_BIN
            ),
        )];
        assert!(agent_can_retrieve(&p, || true));
        p.entitlements
            .tools
            .insert(0, rule("mcp__mur-tools__*", ToolPolicy::Deny));
        assert!(!agent_can_retrieve(&p, || true));
    }

    #[test]
    fn the_server_matches_with_or_without_an_exe_suffix() {
        let mut p = profile_without_builtin();
        p.entitlements
            .tools
            .insert(0, rule("bash", ToolPolicy::Deny));
        for cmd in [
            "/home/x/.mur/mcp-servers/mur-mcp-server",
            "/home/x/.mur/mcp-servers/mur-mcp-server.exe",
            "/home/x/.mur/mcp-servers/MUR-MCP-SERVER.EXE",
        ] {
            p.mcp_servers = vec![server("mur-tools", cmd)];
            assert!(
                agent_can_retrieve(&p, || true),
                "{cmd} should be a retrieval route"
            );
        }
        p.mcp_servers = vec![server("mur-tools", "/home/x/bin/mur-mcp-server.sh")];
        assert!(
            !agent_can_retrieve(&p, || true),
            "a lookalike script is not the server"
        );
    }

    /// #2951 review r3: the route remembers each eligible server's own wire
    /// name, sanitized the way the registry names it, so a request that
    /// offers only another server's `mur_retrieve` does not count.
    #[test]
    fn the_route_is_matched_by_the_eligible_servers_wire_name() {
        let mut p = profile_without_builtin();
        p.entitlements
            .tools
            .insert(0, rule("bash", ToolPolicy::Deny));
        p.mcp_servers = vec![
            server("mur/tools", "mur-mcp-server"),
            server("other", "/usr/bin/other-mcp"),
        ];
        let routes = detect_routes::<()>(&p, || None).expect("an MCP route");
        assert_eq!(
            routes.mcp_tools,
            vec!["mcp__mur_tools__mur_retrieve".to_owned()]
        );
        let offered = |names: &[&'static str]| routes.offered(names.iter().copied()).has_mcp();
        assert!(offered(&["mcp__mur_tools__mur_retrieve"]));
        assert!(!offered(&["mcp__other__mur_retrieve"]));
        assert!(!offered(&[]));
    }

    #[test]
    fn a_third_party_server_is_not() {
        let mut p = profile_without_builtin();
        p.entitlements
            .tools
            .insert(0, rule("bash", ToolPolicy::Deny));
        p.mcp_servers = vec![server("github", "/usr/bin/github-mcp")];
        assert!(!agent_can_retrieve(&p, || true));
    }
}
