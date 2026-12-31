//! Boot-time runtime preparation: telemetry, hooks, and skills.

use std::sync::Arc;

use crate::companion::clock::SystemClock;
use crate::hooks::{HookChain, HookCtx, TelemetryEmitter};
use crate::profile::Profile;
use crate::skills::RuntimeSkills;
use crate::telemetry_writer::{TelemetryWriter, WriterTelemetryEmitter};
use mur_common::config::SkillsConfig;
use mur_common::skill::aggregator::{StatsAggregator, StatsEvent};
use mur_common::telemetry::{
    METHOD_SKILL_EXECUTED, MUR_SKILL_DURATION_MS, MUR_SKILL_MANIFEST_DIGEST, MUR_SKILL_NAME,
    MUR_SKILL_OUTCOME, MUR_SKILL_VERSION,
};
use tokio_util::sync::CancellationToken;

/// Telemetry writer + notification routing + hook chain + skills loaded once at boot.
pub(crate) async fn prepare_runtime(
    agent_home: &std::path::Path,
    profile: &Profile,
    socket_enabled: bool,
    live_profile: &Arc<crate::live_profile::LiveProfile>,
    // Boot snapshot of config.yaml, read before the seal (#1796).
    boot_cfg: &mur_common::config::Config,
) -> anyhow::Result<(
    TelemetryWriter,
    tokio::sync::mpsc::Receiver<serde_json::Value>,
    tokio::sync::mpsc::Receiver<serde_json::Value>,
    tokio::sync::mpsc::Sender<serde_json::Value>,
    HookChain,
    HookCtx,
    CancellationToken,
    Arc<RuntimeSkills>,
    SkillsConfig,
    mur_common::config::MemoryConfig,
)> {
    let (writer, notif_rx) = TelemetryWriter::new(
        agent_home.join("telemetry"),
        profile.inner.name.clone(),
        profile.inner.id.clone(),
    )
    .await?;

    // Notification routing: Event → serde_json::Value channels for transports.
    let (stdio_notif_tx, stdio_notif_rx) = tokio::sync::mpsc::channel(256);
    let (sock_notif_tx, sock_notif_rx) = tokio::sync::mpsc::channel(256);
    // A clone for the message/send handler to stream token deltas over the same
    // socket-notification channel that telemetry events use.
    let sock_notif_tx_for_dispatch = sock_notif_tx.clone();

    // M5a: stats aggregator — flushes skill execution counters to
    // ~/.mur/skills/<name>/stats.json sidecars on a 64-event / 2 s tick.
    let mur_home = mur_common::home::mur_home();
    let (stats_tx, stats_rx) = tokio::sync::mpsc::channel::<StatsEvent>(256);
    let _stats_aggregator = StatsAggregator::spawn(mur_home.clone(), stats_rx);

    tokio::spawn(async move {
        let mut rx = notif_rx;
        while let Some(n) = rx.recv().await {
            let method = n.get("method").and_then(|m| m.as_str()).unwrap_or("");
            let v = serde_json::to_value(&n).unwrap_or_default();
            if socket_enabled {
                let _ = sock_notif_tx.send(v).await;
            } else {
                let _ = stdio_notif_tx.send(v).await;
            }
            // Fan-out: forward skill execution events to the stats aggregator.
            if method == METHOD_SKILL_EXECUTED {
                let p = &n["params"];
                let skill_name = p[MUR_SKILL_NAME].as_str().unwrap_or("").to_string();
                let skill_version = p[MUR_SKILL_VERSION].as_str().unwrap_or("").to_string();
                let manifest_digest = p[MUR_SKILL_MANIFEST_DIGEST]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                let outcome = p[MUR_SKILL_OUTCOME].as_str().unwrap_or("not_evaluated");
                let _duration_ms = p[MUR_SKILL_DURATION_MS].as_u64().unwrap_or(0);
                if !skill_name.is_empty() {
                    let _ = stats_tx
                        .send(StatsEvent {
                            skill_name,
                            skill_version,
                            manifest_digest,
                            success: outcome == "success",
                            failure: outcome == "failure",
                            now: chrono::Utc::now(),
                        })
                        .await;
                }
            }
        }
    });

    let telemetry_emitter: Arc<dyn TelemetryEmitter> =
        Arc::new(WriterTelemetryEmitter::new(writer.sender()));
    let live = live_profile.clone();
    let hook_chain = crate::hooks::builder::build_chain(
        &profile.inner,
        agent_home,
        &mur_home,
        Arc::new(move || live.current()),
    );
    let mcp_server_binaries = rule11_binaries(
        &profile.inner,
        &crate::sandbox::search_dirs::mcp_child_path(
            profile.inner.entitlements.processes.spawn.mode,
        ),
    );

    // #2533: an entry that launches the Hub GUI is dropped by
    // `enabled_mcp_servers` (never verified, never spawned) rather than
    // refusing startup. Say so, once, with the fix.
    for e in profile.inner.hub_gui_mcp_entries() {
        tracing::warn!(
            mcp = %e.name,
            command = %e.command,
            "MCP entry launches the Hub desktop app, not an MCP server; skipping it. \
             Run `mur agent mcp remove {} {}`, then `/browser live` to set it up correctly.",
            profile.inner.name,
            e.name,
        );
    }

    // B0 rules 11 + 6: MCP supply-chain admission control. Runs BEFORE the
    // hook chain because it must be able to abort startup — `on_startup` is an
    // observe-only phase that folds hook errors into warnings, which is why
    // these two rules never refused anything until #791.
    crate::hooks::b0::verify_mcp_supply_chain(&mcp_server_binaries, &profile.inner)
        .map_err(|e| anyhow::anyhow!(e))?;

    // code-nav 2.4: `kind: serena` entries must pin an existing project and
    // pass the C1–C9 preflight. Failures are entry-scoped (#1979, #2136):
    // warned inside and returned here instead of aborting, so one bad entry
    // cannot take the agent down. Its spawn gate reruns the same checks and
    // still refuses, so the tools/list failure lands in `mcp_status.json`,
    // which `mur agent doctor` reports. Only a tool-prefix clash still aborts
    // startup — the spawn gate cannot see it.
    let _skipped =
        crate::mcp::serena::verify_entries(&profile.inner.enabled_mcp_servers(), agent_home)
            .map_err(|e| anyhow::anyhow!(e))?;

    let hook_ctx = HookCtx {
        agent_name: profile.inner.name.clone(),
        agent_uuid: profile.inner.id.clone(),
        run_id: format!("supervisor-{}", uuid::Uuid::now_v7()),
        task_id: None,
        clock: Arc::new(SystemClock),
        telemetry: telemetry_emitter.clone(),
        agent_home: agent_home.to_path_buf(),
        turn_id: 0,
        turn_flags: Vec::new(),
        entitlements: profile.inner.entitlements.clone(),
        mcp_server_binaries,
        consented_egress: crate::hooks::b0::consented_egress::consented_egress(
            &profile.inner.enabled_mcp_servers(),
            mur_common::mcp_first_party::current_install_dir().as_deref(),
        ),
        cwd: None,
        bash_path: None,
    };
    let hook_cancel = CancellationToken::new();
    hook_chain
        .on_startup(&hook_ctx, &profile.inner, &hook_cancel)
        .await;

    let skills_cfg = boot_cfg.skills.clone();
    let memory_cfg = boot_cfg.memory.clone();
    let loaded = crate::skills::drop_forgotten_notes(
        &mur_home,
        &profile.inner.name,
        mur_common::skill::loader::load_all(&mur_home, &profile.inner.name),
    );
    // #717: surface profile.yaml skill refs that don't resolve, distinguishing
    // missing (ref written but files never installed) from malformed (files
    // exist but no longer parse) so the log names the actual root cause.
    for r in &profile.inner.skills {
        use mur_common::skill::loader::SkillRefStatus;
        match mur_common::skill::loader::skill_ref_status(agent_home, r) {
            SkillRefStatus::Loadable => {}
            SkillRefStatus::Missing { path } => tracing::warn!(
                skill_ref = %r,
                path = %path.display(),
                "profile.yaml references a skill that is not installed (file not found); \
                 install it with `mur agent skill add` or remove the ref"
            ),
            SkillRefStatus::Malformed { path, error } => tracing::warn!(
                skill_ref = %r,
                path = %path.display(),
                error = %error,
                "profile.yaml references a skill whose file exists but no longer parses \
                 as a valid skill; re-install or remove it"
            ),
            SkillRefStatus::CorruptRef { reason } => tracing::warn!(
                skill_ref = %r,
                reason = %reason,
                "profile.yaml holds a corrupted skill ref; the skills it names may well be \
                 installed — installing anything will not help"
            ),
        }
    }
    // The profile denylist, captured once so reloads apply the same gate the
    // boot load did. Cloned out of the profile because a reload can fire long
    // after this borrow ends.
    // The whole profile, not a hand-picked subset: `skill_enabled` reads a
    // denylist AND an add-on group's enabled flag today, and rebuilding a
    // partial `AgentProfile` here would silently stop gating on whatever it
    // learns to read next. Read live: `disabled_skills` and `addons` are hot
    // fields, so a toggle in profile.yaml reaches the next turn. The live
    // profile's generation is folded into the skills fingerprint, because a
    // gate-only edit moves no skill file.
    let gate = live_profile.clone();
    let enabled: Box<dyn Fn(&str) -> bool + Send + Sync> =
        Box::new(move |name: &str| gate.current().skill_enabled(name));
    let loaded: Vec<_> = loaded.into_iter().filter(|s| enabled(&s.name)).collect();
    let generation = live_profile.clone();
    let runtime_skills = Arc::new(
        RuntimeSkills::build(loaded)
            .reloadable(&mur_home, &profile.inner.name, enabled)
            // `current()` first: the skills check runs before anything else
            // in the turn has looked at profile.yaml, and without it a gate
            // edit would land one turn late.
            .with_gate_generation(move || {
                let _ = generation.current();
                generation.generation()
            }),
    );

    Ok((
        writer,
        stdio_notif_rx,
        sock_notif_rx,
        sock_notif_tx_for_dispatch,
        hook_chain,
        hook_ctx,
        hook_cancel,
        runtime_skills,
        skills_cfg,
        memory_cfg,
    ))
}

/// The binaries B0 rule 11 signature-checks: every enabled MCP server's
/// command, resolved the way the spawn resolves it.
///
/// Resolve against the same child PATH the spawn uses (`mcp_client::spawn`),
/// so the B0 signature/pin checks (rules 6 & 11) inspect the same binary
/// `Command::new` will exec — including under a Hub-spawned sidecar whose
/// ambient GUI PATH lacks the standard install dirs. A bare `node`/`npx` taken
/// verbatim is a CWD-relative path that doesn't exist, which silently skips
/// both checks. Unresolvable → drop (treated as "uninstalled", matching the
/// soft-fail behaviour in rule 6).
///
/// Enabled entries only, for the same reason rule 6 filters: a disabled
/// server is never spawned, so it has no business refusing startup — and
/// `mcp disable` has to stay a way out. A Hub GUI entry is dropped by
/// `enabled_mcp_servers` too (#2533), so it is never signature-checked.
pub(crate) fn rule11_binaries(
    profile: &mur_common::AgentProfile,
    path_var: &std::ffi::OsStr,
) -> Vec<std::path::PathBuf> {
    profile
        .enabled_mcp_servers()
        .iter()
        // The whole command, as the spawn resolves it: args live in `args`,
        // so a space here is part of the path
        // (`~/Library/Application Support/…/node`), not a separator. And
        // through the launch resolver, so rule 11 checks the bundled
        // `mur-mcp-server` the spawn redirects to, not a PATH copy (#1984).
        .filter_map(|s| mur_common::exec::resolve_mcp_launch_in(path_var, &s.command).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::rule11_binaries;
    use mur_common::agent::{AgentProfile, McpServerEntry};

    /// #2533: rule 11 must not signature-check a Hub GUI entry. The binary
    /// exists and resolves, so only the filter keeps it out; a real server
    /// beside it is still checked.
    #[test]
    fn rule_11_never_checks_a_hub_gui_entry() {
        let dir = tempfile::tempdir().unwrap();
        let hub = dir.path().join("mur-hub-gui");
        let server = dir.path().join("server");
        std::fs::write(&hub, b"x").unwrap();
        std::fs::write(&server, b"x").unwrap();
        let entry = |name: &str, path: &std::path::Path| McpServerEntry {
            name: name.into(),
            command: path.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let mut profile = AgentProfile::default_for_tests();
        profile.mcp_servers = vec![entry("browser", &hub)];
        let path_var = std::ffi::OsString::new();
        assert!(rule11_binaries(&profile, &path_var).is_empty());

        profile.mcp_servers.push(entry("real", &server));
        assert_eq!(
            rule11_binaries(&profile, &path_var),
            [server.canonicalize().unwrap()]
        );
    }
}
