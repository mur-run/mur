use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mur_common::agent::AgentProfile;
use mur_common::companion::Formality;

use super::{
    Hook, HookChain, b0::B0SafetyHook, companion_voice::CompanionVoiceHook, ledger::LedgerHook,
    telemetry::TelemetryHook, voice_input::VoiceInputHook,
};
use crate::companion::voice::{VoiceInput, compose_with_overrides};
use crate::voice::stt::{VadGate, WhisperStt};

/// Tool name `mur-mcp-server` serves the stub's retrieval route under.
const RETRIEVE_TOOL: &str = "mur_retrieve";

/// Whether `profile` has any way to read an offloaded output back: the `bash`
/// builtin running `mur retrieve <hash>`, or a `mur-mcp-server` entry
/// serving `mur_retrieve`, neither denied by a tool rule.
///
/// The bash route also needs the sandbox to let the agent exec the `mur` CLI
/// (`mur_cli_runs`): an allowed `bash` whose spawn policy refuses `mur`
/// (#2317 denies it in every exec dir unless allowlisted) cannot retrieve.
/// Evaluated only when `bash` itself is open, because building the policy
/// is not free.
///
/// The compression stub tells the model to call `mur_retrieve`. An agent with
/// neither route (a research worker whose only tool is its gateway) cannot, so
/// offloading its page fetches strands the content behind a hash it can never
/// open. Such agents must see their tool output in full.
fn agent_can_retrieve(profile: &AgentProfile, mur_cli_runs: impl FnOnce() -> bool) -> bool {
    use mur_common::agent::{ToolPolicy, resolve_tool_policy_opt};
    let rules = &profile.entitlements.tools;
    let open = |tool: &str| resolve_tool_policy_opt(rules, tool) != Some(ToolPolicy::Deny);
    if open("bash") && mur_cli_runs() {
        return true;
    }
    profile.mcp_servers.iter().any(|m| {
        is_mcp_server_bin(&m.command) && open(&format!("mcp__{}__{RETRIEVE_TOOL}", m.name))
    })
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

/// Would this agent's `bash` tool actually run `mur retrieve`? The stub names
/// the CLI by bare name, so the shell resolves it on the PATH the bash tool
/// hands its child (`augmented_path`) — not wherever the runtime would find
/// `mur` (`MUR_BIN`, beside the runtime). See [`mur_cli_runs_on`].
fn mur_cli_runs(profile: &AgentProfile, agent_home: &Path) -> bool {
    let path = crate::tools::bash::augmented_path(std::env::var("PATH").ok().as_deref());
    mur_cli_runs_on(profile, agent_home, std::ffi::OsStr::new(&path))
}

/// `mur_cli_runs` against an explicit bash `PATH`. First the CLI must exist
/// on that PATH; a missing one is no route under any spawn mode or sandbox
/// backend. Then the sandbox must let the agent exec the resolved absolute
/// path, asked of the same policy the kernel seal is built from. A wrong
/// "no" costs uncompressed output; a wrong "yes" strands it.
fn mur_cli_runs_on(profile: &AgentProfile, agent_home: &Path, bash_path: &std::ffi::OsStr) -> bool {
    use crate::sandbox::{SandboxPolicy, policy::ExecBackend};
    let Some(cli) = find_mur_on(bash_path) else {
        return false;
    };
    if profile.entitlements.processes.spawn.mode == mur_common::agent::SpawnMode::Any {
        return true;
    }
    let cli = std::fs::canonicalize(&cli).unwrap_or(cli);
    SandboxPolicy::from_entitlements(&profile.entitlements, agent_home)
        .may_exec(ExecBackend::current(), &cli)
}

/// The first `mur` executable on `path`, as a shell would pick it.
fn find_mur_on(path: &std::ffi::OsStr) -> Option<std::path::PathBuf> {
    const CLI: &str = if cfg!(windows) { "mur.exe" } else { "mur" };
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(CLI))
        .find(|f| is_executable(f))
}

fn is_executable(f: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        f.is_file()
    }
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
pub fn build_chain(profile: &AgentProfile, agent_home: &Path, mur_home: &Path) -> HookChain {
    let cfg = &profile.hooks;

    let mut chain: Vec<Arc<dyn Hook>> = vec![
        Arc::new(TelemetryHook::new()) as Arc<dyn Hook>,
        Arc::new(B0SafetyHook::new()),
    ];

    // Auto-compression of oversized tool outputs (Surface 2). Gated by
    // compress.yaml `auto.enabled` + `auto.agent_runtime`.
    // Offloads land in the agent's OWN store (`compress-agents/<name>`), the
    // one CCR store its sandbox grants; every other store is denied to it.
    let ccfg = mur_compress::CompressConfig::load(mur_home);
    if ccfg.auto.enabled
        && ccfg.auto.agent_runtime
        && agent_can_retrieve(profile, || mur_cli_runs(profile, agent_home))
        && let Some(dir) = mur_compress::store_path::store_dir_for_home(agent_home)
    {
        chain.push(Arc::new(super::compress::CompressHook::new(
            dir,
            ccfg.for_agent_store(),
        )));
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
mod retrieve_tests {
    use super::{agent_can_retrieve, mur_cli_runs_on};
    use mur_common::agent::{AgentProfile, McpServerEntry, SpawnMode, ToolPolicy, ToolRule};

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

    /// A research worker: one gateway, `bash` denied. Nothing can open a hash.
    #[test]
    fn a_gateway_only_worker_cannot_retrieve() {
        let mut p = AgentProfile::default_for_tests();
        p.mcp_servers = vec![server("research-gateway", "mur-research-gateway")];
        p.entitlements.tools = vec![rule("bash", ToolPolicy::Deny)];
        assert!(!agent_can_retrieve(&p, || true));
    }

    #[test]
    fn bash_is_a_retrieval_route() {
        let p = AgentProfile::default_for_tests();
        assert!(agent_can_retrieve(&p, || true));
    }

    /// `bash` is allowed but the sandbox will not exec `mur` (#2317): the
    /// bash route is closed, and with no MCP route there is none at all.
    #[test]
    fn bash_without_the_mur_cli_is_not_a_retrieval_route() {
        let mut p = AgentProfile::default_for_tests();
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
        let mut p = AgentProfile::default_for_tests();
        p.entitlements.tools = vec![rule("bash", ToolPolicy::Deny)];
        assert!(!agent_can_retrieve(&p, || panic!("sandbox consulted")));
    }

    #[test]
    fn a_first_party_mcp_server_is_a_retrieval_route() {
        let mut p = AgentProfile::default_for_tests();
        p.entitlements.tools = vec![rule("bash", ToolPolicy::Deny)];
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
            .push(rule("mcp__mur-tools__*", ToolPolicy::Deny));
        assert!(!agent_can_retrieve(&p, || true));
    }

    #[test]
    fn the_server_matches_with_or_without_an_exe_suffix() {
        let mut p = AgentProfile::default_for_tests();
        p.entitlements.tools = vec![rule("bash", ToolPolicy::Deny)];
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

    /// The bash route resolves `mur` the way the shell will: by name on the
    /// PATH bash is given. Nothing there means no route, even when the spawn
    /// policy would exec anything.
    #[test]
    fn bash_has_no_route_when_mur_is_not_on_its_path() {
        let mut p = AgentProfile::default_for_tests();
        p.entitlements.processes.spawn.mode = SpawnMode::Any;
        let empty = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        assert!(!mur_cli_runs_on(&p, home.path(), empty.path().as_os_str()));
    }

    /// A `mur` that exists somewhere (`MUR_BIN`, beside the runtime) but not
    /// on bash's PATH is not reachable by `mur retrieve`; one on it is.
    #[test]
    fn bash_finds_mur_only_on_its_own_path() {
        let mut p = AgentProfile::default_for_tests();
        p.entitlements.processes.spawn.mode = SpawnMode::Any;
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fake_mur(elsewhere.path());
        let _env = mur_common::test_env::EnvGuard::set([(
            "MUR_BIN",
            elsewhere.path().join("mur").as_os_str().to_owned(),
        )]);
        let on_path = tempfile::tempdir().unwrap();
        assert!(!mur_cli_runs_on(
            &p,
            home.path(),
            on_path.path().as_os_str()
        ));
        fake_mur(on_path.path());
        assert!(mur_cli_runs_on(&p, home.path(), on_path.path().as_os_str()));
    }

    fn fake_mur(dir: &std::path::Path) {
        let name = if cfg!(windows) { "mur.exe" } else { "mur" };
        let f = dir.join(name);
        std::fs::write(&f, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn a_third_party_server_is_not() {
        let mut p = AgentProfile::default_for_tests();
        p.entitlements.tools = vec![rule("bash", ToolPolicy::Deny)];
        p.mcp_servers = vec![server("github", "/usr/bin/github-mcp")];
        assert!(!agent_can_retrieve(&p, || true));
    }
}
