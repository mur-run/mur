//! The one desired state of a deep-research worker profile (spec §5).
//!
//! `provision_one` (fresh workers) and `setup`'s rerun (existing workers) both
//! go through [`reconcile`], so a setting added here reaches old installs too.
//! Never touched: the gateway's `network` block, pin and egress authorization,
//! and the render-browser grant — each is its own consented step.

use std::path::Path;

use anyhow::Result;
use mur_common::agent::{AgentProfile, NetworkOutboundMode, ToolPolicy};
use mur_common::research_gateway::RESEARCH_GATEWAY_FETCH_TOOL;

use super::{
    GATEWAY_MCP_COMMAND, GATEWAY_MCP_NAME, OBSCURA_RELATIVE, OBSCURA_WORKER_RELATIVE,
    RENDER_ENGINE_OBSCURA, upsert_tool_rule,
};
use crate::cmd::agent::mcp_add::{McpAddPin, cmd_mcp_add};
use crate::cmd::agent::{load_profile_for_edit, save_profile};

/// Loopback hosts every worker may reach, so it can talk to its own LLM
/// endpoint (local cc-proxy). This is NOT web-research egress — that stays the
/// gateway's separate, explicit-consent grant.
pub(super) const WORKER_LLM_ALLOW_HOSTS: [&str; 2] = ["localhost", "127.0.0.1"];

/// Built-in tools DENIED for a research worker. A worker searches, fetches and
/// reports in text. Left at the default `Ask` these gate on a HITL prompt that
/// has no answerer in a headless fleet turn, so the turn times out and FAILS
/// (seen live with `bash` on 2026-07-10 and `open_item` on 2026-09-20). Denied
/// tools are not advertised, so the model never calls them.
///
/// `mur_retrieve` is deliberately absent: it needs no approval and is the
/// worker's way back to an offloaded output.
pub(super) const WORKER_DENIED_BUILTIN_TOOLS: [&str; 5] =
    ["bash", "read_file", "write_file", "edit_file", "open_item"];

/// What [`reconcile`] did to one worker.
pub(crate) struct Reconciled {
    /// Human-readable changes; empty means the worker was already up to date.
    pub changes: Vec<String>,
    /// True when a change only applies after the agent restarts.
    pub needs_restart: bool,
}

/// Bring worker `name` to the desired state and save it if anything changed.
/// Reads its home from `MUR_HOME`, like the profile helpers it calls.
pub(crate) fn reconcile(
    mur_home: &Path,
    name: &str,
    model: &str,
    render_engine: Option<&str>,
) -> Result<Reconciled> {
    let (_, before) = load_profile_for_edit(name)?;
    if !before
        .mcp_servers
        .iter()
        .any(|s| s.name == GATEWAY_MCP_NAME)
    {
        // Deliberately NOT `mcp_add_with_network` (#1647): the entry is
        // installed with `network: None`; egress is a separate consent step.
        cmd_mcp_add(
            name,
            GATEWAY_MCP_NAME,
            GATEWAY_MCP_COMMAND,
            &[],
            &[],
            McpAddPin {
                force: true,
                ..Default::default()
            },
        )?;
    }
    let (path, mut profile) = load_profile_for_edit(name)?;
    apply_worker_settings(&mut profile, mur_home, model, render_engine);
    let diff = AgentProfile::reload_diff(&before, &profile);
    if !diff.is_empty() {
        save_profile(&path, &mut profile)?;
    }
    let needs_restart = !diff.cold.is_empty();
    let mut changes = diff.cold;
    changes.extend(diff.hot);
    Ok(Reconciled {
        changes,
        needs_restart,
    })
}

/// Enforce the spec §5 table on `p`. Idempotent; only ever adds to the
/// operator's allow-list and exemption list.
fn apply_worker_settings(
    p: &mut AgentProfile,
    mur_home: &Path,
    model: &str,
    render_engine: Option<&str>,
) {
    p.model_ref = Some(model.to_string());

    // ProxyOnly: all general outbound TCP denied, so every fetch goes through
    // the audited proxy. The allow-list keeps the loopback LLM reachable.
    let outbound = &mut p.entitlements.network.outbound;
    outbound.mode = NetworkOutboundMode::ProxyOnly;
    for host in WORKER_LLM_ALLOW_HOSTS {
        if !outbound.allow_hosts.iter().any(|h| h == host) {
            outbound.allow_hosts.push(host.to_string());
        }
    }

    // The gateway's own tools are pre-approved: headless turns cannot answer
    // a prompt. This grants no egress by itself.
    upsert_tool_rule(
        &mut p.entitlements.tools,
        mur_common::mcp_naming::tool_pattern(GATEWAY_MCP_NAME),
        ToolPolicy::Allow,
    );
    for tool in WORKER_DENIED_BUILTIN_TOOLS {
        upsert_tool_rule(
            &mut p.entitlements.tools,
            tool.to_string(),
            ToolPolicy::Deny,
        );
    }

    // A worker reads whole pages; `fetch` already bounds them by paging.
    for server in p
        .mcp_servers
        .iter_mut()
        .filter(|s| s.name == GATEWAY_MCP_NAME)
    {
        let exempt = &mut server.compress_exempt_tools;
        if !exempt.iter().any(|t| t == RESEARCH_GATEWAY_FETCH_TOOL) {
            exempt.push(RESEARCH_GATEWAY_FETCH_TOOL.to_string());
        }
    }

    // The sandbox's exec search dirs exclude `~/.mur/aura/`, so the opt-in
    // obscura engine needs both absolute paths granted.
    if render_engine == Some(RENDER_ENGINE_OBSCURA) {
        for rel in [OBSCURA_RELATIVE, OBSCURA_WORKER_RELATIVE] {
            let abs = mur_home.join(rel).to_string_lossy().to_string();
            if !p.entitlements.processes.spawn.allowed.contains(&abs) {
                p.entitlements.processes.spawn.allowed.push(abs);
            }
        }
    }
}

#[cfg(all(test, unix))] // provision() writes a Unix runtime symlink
mod tests {
    use super::*;
    use crate::cmd::deep_research::provision::{DEFAULT_WORKER_MODEL, provision};

    fn fresh_worker() -> (tempfile::TempDir, mur_common::test_env::EnvGuard, String) {
        let mut envg = mur_common::test_env::EnvGuard::hold();
        envg.track_var("MUR_HOME");
        let tmp = tempfile::tempdir().unwrap();
        envg.set_var("MUR_AGENT_BIN_DIR", tmp.path().join("bin"));
        std::fs::write(
            tmp.path().join("models.yaml"),
            format!(
                "schema_version: 1\nmodels:\n  {DEFAULT_WORKER_MODEL}:\n    provider: anthropic\n    model: claude-haiku-4-5\n"
            ),
        )
        .unwrap();
        let names = provision(tmp.path(), "w", 1, DEFAULT_WORKER_MODEL, None).unwrap();
        (tmp, envg, names[0].clone())
    }

    fn load(home: &Path, name: &str) -> AgentProfile {
        AgentProfile::load(home, name).unwrap()
    }

    #[test]
    fn fresh_worker_is_exempt_and_already_up_to_date() {
        let (tmp, _e, name) = fresh_worker();
        let p = load(tmp.path(), &name);
        assert_eq!(
            p.mcp_servers[0].compress_exempt_tools,
            vec![RESEARCH_GATEWAY_FETCH_TOOL.to_string()]
        );
        assert!(
            !p.entitlements
                .tools
                .iter()
                .any(|r| r.pattern == "mur_retrieve")
        );
        let r = reconcile(tmp.path(), &name, DEFAULT_WORKER_MODEL, None).unwrap();
        assert!(r.changes.is_empty(), "{:?}", r.changes);
        assert!(!r.needs_restart);
    }

    #[test]
    fn old_worker_is_upgraded_and_operator_settings_survive() {
        let (tmp, _e, name) = fresh_worker();
        let (path, mut p) = load_profile_for_edit(&name).unwrap();
        p.entitlements.network.outbound.allow_hosts = vec!["llm.lan".into()];
        p.entitlements.tools.retain(|r| r.pattern != "open_item");
        p.mcp_servers[0].compress_exempt_tools = vec!["search".into()];
        save_profile(&path, &mut p).unwrap();
        let gateway_before = load(tmp.path(), &name).mcp_servers[0].clone();

        let r = reconcile(tmp.path(), &name, DEFAULT_WORKER_MODEL, None).unwrap();
        assert!(r.needs_restart, "{:?}", r.changes);

        let after = load(tmp.path(), &name);
        let hosts = &after.entitlements.network.outbound.allow_hosts;
        assert_eq!(hosts, &["llm.lan", "localhost", "127.0.0.1"]);
        assert!(
            after
                .entitlements
                .tools
                .iter()
                .any(|r| r.pattern == "open_item")
        );
        let gateway = &after.mcp_servers[0];
        assert_eq!(gateway.compress_exempt_tools, ["search", "fetch"]);
        assert_eq!(gateway.network, gateway_before.network);
        assert_eq!(gateway.command, gateway_before.command);
    }

    #[test]
    fn exemption_alone_needs_no_restart_and_a_missing_gateway_returns() {
        let (tmp, _e, name) = fresh_worker();
        let (path, mut p) = load_profile_for_edit(&name).unwrap();
        p.mcp_servers[0].compress_exempt_tools.clear();
        save_profile(&path, &mut p).unwrap();
        let r = reconcile(tmp.path(), &name, DEFAULT_WORKER_MODEL, None).unwrap();
        assert!(!r.changes.is_empty());
        assert!(!r.needs_restart, "{:?}", r.changes);

        let (path, mut p) = load_profile_for_edit(&name).unwrap();
        p.mcp_servers.clear();
        save_profile(&path, &mut p).unwrap();
        let r = reconcile(tmp.path(), &name, DEFAULT_WORKER_MODEL, None).unwrap();
        assert!(r.needs_restart);
        let after = load(tmp.path(), &name);
        assert_eq!(after.mcp_servers[0].name, GATEWAY_MCP_NAME);
        assert!(after.mcp_servers[0].network.is_none());
    }
}
