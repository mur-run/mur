//! `build_provider_runner`; the model-chain hot-switch seam is in `chain_switch.rs`.

use std::sync::Arc;

use tracing::error;

use crate::hitl::HitlApprovals;
use crate::hooks::{HookChain, HookCtx};
use crate::llm::LlmClient;
use crate::mcp::pool::McpPool;
use crate::profile::Profile;
use crate::sandbox::SandboxPolicy;
use crate::skills::RuntimeSkills;
use crate::task_runner::TaskRunner;
use crate::tools::bash::BashTool;
use crate::tools::registry::build_tools;
use mur_common::config::SkillsConfig;
use mur_common::model::ModelEntry;
use tokio_util::sync::CancellationToken;

use super::chain_switch::{RefClientBuilder, chain_switch_handle};
use super::*;

/// Build the LLM-backed TaskRunner for a resolved model entry.
/// Returns (runner, optional LLM client for companion sharing, optional McpPool for shutdown).
#[allow(clippy::too_many_arguments)]
pub async fn build_provider_runner(
    force_echo: bool,
    agent_home: &std::path::Path,
    profile: &Profile,
    egress_proxy: Option<crate::sandbox::egress_proxy::EgressProxyHandle>,
    runtime_skills: Arc<RuntimeSkills>,
    skills_cfg: SkillsConfig,
    memory_cfg: mur_common::config::MemoryConfig,
    hook_chain: &HookChain,
    hook_ctx: &HookCtx,
    hook_cancel: &CancellationToken,
    pending_approvals: Option<HitlApprovals>,
    notifier: Option<tokio::sync::mpsc::Sender<serde_json::Value>>,
    hitl_timeout_secs: u32,
    // The two `limits:` scopes this process can see (spec §3.4).
    limits: (
        mur_common::limits::Limits,
        Option<mur_common::limits::Limits>,
    ),
    // Routing telemetry sink (Phase B, Task 5) — `Some(writer.sender())` from
    // the caller's already-constructed `TelemetryWriter`. Only the routed
    // (`FallbackLlmClient`) path below records `Event::Routing`; the
    // single-model path has nothing to route between, so it's left alone.
    telemetry: Option<tokio::sync::mpsc::Sender<crate::telemetry_writer::Event>>,
    // Supervisor's pre-sandbox-loaded keypair (#858: never lazy-load identity
    // after the sandbox applies) — signs memory proposals dropped by the
    // built-in remember tool (P2c-2).
    identity: Arc<mur_common::identity::AgentIdentity>,
    // Credentials the user handed this agent: exported into the bash tool's
    // children and masked out of every tool result. Loaded pre-seal by the
    // caller, because a keychain is unreachable once the sandbox closes.
    secrets: Arc<crate::secrets::SecretVault>,
    // B1 seal state for this boot, from the supervisor's `sandbox_record`.
    sandbox_enforcing: bool,
    // Boot snapshot of config.yaml, read before the seal (#1796). Every
    // boot-once setting below comes from here, never a post-seal re-read.
    boot_cfg: &mur_common::config::Config,
    // The ssh-agent proxy socket and O2 client env, when the proxy is running
    // (see `tools::bash_env::SshChild`).
    ssh: Option<crate::tools::bash_env::SshChild>,
    // Co-watching: the session its tools share with the supervisor's loop.
    watch: Arc<crate::watch::CoWatch>,
) -> anyhow::Result<(
    Arc<TaskRunner>,
    Option<Arc<dyn LlmClient>>,
    Option<Arc<McpPool>>,
    Option<Arc<crate::llm::switchable::ModelSwitchHandle>>,
)> {
    if force_echo {
        return Ok((Arc::new(TaskRunner::new_stub_echo()), None, None, None));
    }

    let resolved = crate::supervisor::resolve_model_entry(&profile.inner);
    // Keep the reason. A failure that borrows a legitimate provider's identity
    // is indistinguishable from that provider being chosen on purpose — which
    // is exactly how a broken agent came up as a parrot: resolution failed, the
    // fallback wrote `provider: "echo"`, and the `"echo"` arm below could no
    // longer tell "the user asked for a stub" from "this agent has no model".
    let unresolved: Option<String> = resolved.as_ref().err().map(|e| format!("{e:#}"));
    if let Some(ref e) = unresolved {
        error!(error = %e, "model resolution failed — the agent will report it, not echo");
    }
    let entry = resolved.unwrap_or_else(|_| ModelEntry {
        provider: UNRESOLVED_PROVIDER.into(),
        model: String::new(),
        base_url: None,
        secret: None,
        capabilities: vec![],
        params: serde_json::Value::Null,
        tier: None,
        cost_per_1k_tokens: None,
        ..Default::default()
    });

    // Build MCP pool from the agent profile's configured servers, then discover
    // and filter tools concurrently before constructing the runner.
    let sandbox_policy = SandboxPolicy::from_entitlements(&profile.inner.entitlements, agent_home);
    // Phase-1 enable/disable: drop servers disabled for this agent so they
    // are never spawned and never advertised in tools/list.
    let enabled_mcp = profile.inner.enabled_mcp_servers();
    // The egress proxy (if any) was started by supervisor::entrypoint()
    // BEFORE the kernel sandbox sealed, so its port is carved into the
    // profile and sandboxed children can dial it. See mur_common::agent::entries_need_egress.
    let egress = egress_proxy;
    let pool = McpPool::new(enabled_mcp.clone(), sandbox_policy, egress, ssh.clone());
    // MUR_HOME-aware home dir — same expression as `prepare_runtime`/`supervisor/mod.rs`
    // (the old inline "local"-arm recompute below ignored MUR_HOME; unifying on
    // this shared value is a disclosed, intentional bug-fix — see task-7-report.md).
    let mur_home = mur_common::home::mur_home();

    // Issue #591 / runtime-file-tools-cwd: bash and the three file tools share
    // ONE session cwd (initial value = agent_home). The bash tool's `cwd`
    // parameter updates it; file tools resolve relative paths against the
    // current snapshot. A `cd` inside a bash subprocess is NOT retained.
    let session_cwd = crate::tools::fs_policy::SessionCwd::new(agent_home.to_path_buf());
    let bash_jobs = crate::tools::bash_jobs::JobTable::new();
    // #2333: spools are never removed otherwise; age them out off-thread.
    crate::tools::bash_spool_sweep::sweep_in_background(
        agent_home.join(crate::tools::bash_jobs::SPOOL_DIR),
        bash_jobs.clone(),
    );
    // #2344: SSH facts at boot (entitlements are cold), and whether the
    // `ssh_request` route is open — the prompt and the bash hints name it only
    // when the tool is actually registered.
    let ssh_facts = crate::tools::ssh_request::SshFacts::new(
        &profile.inner.entitlements.ssh,
        &profile.inner.entitlements.processes,
    );
    let ssh_route = mur_common::agent::resolve_tool_policy(
        &profile.inner.entitlements.tools,
        crate::tools::ssh_request::SSH_REQUEST,
    ) != mur_common::agent::ToolPolicy::Deny;
    let bash = Arc::new(
        BashTool::new(agent_home.to_path_buf(), session_cwd.clone())
            .with_agent(mur_home.clone(), profile.inner.name.clone())
            // From the profile already in memory: the agent cannot read its own
            // profile.yaml back (issue #712), so anything that re-reads it here
            // returns nothing and the denial goes unexplained.
            .with_write_grants(
                profile
                    .inner
                    .entitlements
                    .filesystem
                    .write
                    .iter()
                    .map(|w| crate::sandbox::policy::expand_entitlement_path(w))
                    .collect(),
            )
            .with_secrets(secrets.clone())
            .with_jobs(bash_jobs.clone())
            .with_ssh(ssh.clone())
            .with_ssh_request(ssh_route)
            // The seal confines bash children too; they are told so (#2516).
            .with_sealed(sandbox_enforcing)
            // Same helper as the kernel grant; Err already logged there.
            .with_scratch_dir(crate::agent_paths::agent_scratch_dir(agent_home).ok())
            // D10: `hooks.trash_guard` is the switch for `rm` → trash.
            .with_trash(profile.inner.hooks.trash_guard.then(|| {
                crate::tools::bash_trash::BashTrash {
                    agent_home: agent_home.to_path_buf(),
                    agent_name: profile.inner.name.clone(),
                    deletion: profile.inner.action_pipeline.deletion.clone(),
                }
            })),
    );
    let bash_exec: Arc<dyn crate::tools::ToolExecutor> = bash.clone();
    let bash_def = bash_exec.def();
    // Issue #712: the file tools must never write the agent's own
    // SELF_PROTECTED_AGENT_FILES, whatever the profile grants.
    // Issue #712 protects this agent's own profile/key. The launch chain
    // protects every OTHER agent's, plus the binary and the autostart entries
    // that start them — none of which any entitlement may authorise.
    let (tool_fs, launch_chain) = crate::tools::fs_policy::file_tool_policy(
        profile.inner.entitlements.filesystem.clone(),
        agent_home,
    );
    let read_file_exec: Arc<dyn crate::tools::ToolExecutor> =
        Arc::new(crate::tools::read_file::ReadFileTool::new(
            session_cwd.clone(),
            tool_fs.clone(),
            launch_chain.clone(),
        ));
    let read_file_def = read_file_exec.def();
    let write_file_exec: Arc<dyn crate::tools::ToolExecutor> =
        Arc::new(crate::tools::write_file::WriteFileTool::new(
            session_cwd.clone(),
            tool_fs.clone(),
            launch_chain.clone(),
            profile.inner.name.clone(),
        ));
    let write_file_def = write_file_exec.def();
    let edit_file_exec: Arc<dyn crate::tools::ToolExecutor> =
        Arc::new(crate::tools::edit_file::EditFileTool::new(
            session_cwd.clone(),
            tool_fs.clone(),
            launch_chain.clone(),
            profile.inner.name.clone(),
        ));
    // The project's AGENTS.md/CLAUDE.md reach the prompt through the file
    // tools' own entitlement and launch chain — never a wider view than
    // `read_file` would give the model.
    let project_instructions =
        crate::project_instructions::ProjectInstructions::new(tool_fs, launch_chain);
    // Where a turn's `context.cwd` may move the session cwd: anything the
    // profile lets the agent read or write, plus its own home (the initial
    // value). Same `~` expansion as the tool gate, via `under_any`.
    let cwd_roots: Vec<String> = {
        let fs = &profile.inner.entitlements.filesystem;
        fs.read
            .iter()
            .chain(fs.write.iter())
            .cloned()
            .chain(std::iter::once(agent_home.to_string_lossy().into_owned()))
            .collect()
    };
    let edit_file_def = edit_file_exec.def();
    let mut tools_policy = profile.inner.entitlements.tools.clone();
    let (_defs, mut tool_map) = build_tools(
        Some((bash_def, bash_exec)),
        Some((read_file_def, read_file_exec)),
        Some((write_file_def, write_file_exec)),
        Some((edit_file_def, edit_file_exec)),
        &enabled_mcp,
        &tools_policy,
        crate::tools::registry::McpBackend {
            pool: pool.clone(),
            session_cwd: Some(session_cwd.clone()),
            status_file: Some(agent_home.join(mur_common::agent::MCP_STATUS_FILE)),
        },
    )
    .await;
    // bash_wait / bash_kill ride on bash's registration and policy (D6/D11).
    crate::tools::registry::attach_bash_control(&mut tool_map, bash.control_tools());

    // Built-in fleet_run: registered ONLY for agents allowlisted in the global
    // config (`fleet_run.agents`, deny-by-default) — unauthorized agents never
    // see the tool. An explicit Deny rule in the profile still wins.
    {
        use crate::tools::fleet_run::{FLEET_RUN, FleetRunTool, enabled_in};
        use mur_common::agent::{ToolPolicy, resolve_tool_policy};
        if enabled_in(&boot_cfg.fleet_run, &profile.inner.name)
            && resolve_tool_policy(&tools_policy, FLEET_RUN) != ToolPolicy::Deny
        {
            tool_map.insert(
                FLEET_RUN.to_string(),
                Arc::new(FleetRunTool {
                    mur_home: mur_home.clone(),
                    agent_name: profile.inner.name.clone(),
                    // Loaded before the sandbox sealed, which is the only
                    // reason we still have it: the child cannot read `keys/`.
                    signing: Some(identity.clone()),
                    key_version: profile.inner.identity.key_version,
                    session_cwd: Some(session_cwd.clone()),
                }),
            );
        }
    }
    // Built-in parallel_jobs (#2379); see `tools::parallel_jobs::register`.
    let shadowed_mcp = crate::tools::parallel_jobs::register(
        &mut tool_map,
        &boot_cfg.parallel_jobs,
        &mut tools_policy,
        &enabled_mcp,
        crate::tools::parallel_jobs::ParallelJobsTool {
            mur_home: mur_home.clone(),
            agent_name: profile.inner.name.clone(),
            signing: Some(identity.clone()),
            key_version: profile.inner.identity.key_version,
            session_cwd: Some(session_cwd.clone()),
        },
    );
    // Channel consult, asker side; the rule is `tools::ask::offered`.
    {
        use crate::protocol::methods::channel_consult::checks::platform_refusal;
        use crate::tools::ask::{ASK, AskTool, offered};
        use mur_common::agent::resolve_tool_policy;
        if offered(
            platform_refusal().as_ref(),
            resolve_tool_policy(&tools_policy, ASK),
        ) {
            tool_map.insert(
                ASK.to_string(),
                Arc::new(AskTool {
                    mur_home: mur_home.clone(),
                    agent_name: profile.inner.name.clone(),
                    identity: identity.clone(),
                    key_version: profile.inner.identity.key_version,
                    consult: boot_cfg.consult.clone(),
                    sends_to: profile.inner.communication.sends_to.clone(),
                }),
            );
        }
    }
    // Built-in git push broker tools: registered ONLY for agents allowlisted in
    // the global config (`git_push.enabled` + `git_push.agents`, deny-by-default)
    // — unauthorized agents never see them. An explicit Deny in the profile still
    // wins. No profile rule can approve a push — the tool only queues it; the
    // human approval happens daemon-side on the exact (ref, old, new).
    #[cfg(unix)]
    if crate::tools::git_push::allowed(&boot_cfg.git_push, &profile.inner.name) {
        use crate::tools::git_push::*;
        use mur_common::agent::{ToolPolicy, resolve_tool_policy};
        let agent = profile.inner.name.clone();
        let tools: [(&str, Arc<dyn crate::tools::ToolExecutor>); 3] = [
            (
                GIT_PUSH_REQUEST,
                Arc::new(GitPushRequestTool::new(GitPushCtx {
                    agent: agent.clone(),
                    task_id: None,
                    inbox: mur_common::git_push::inbox_dir(agent_home),
                    registry_path: mur_common::git_push::registry_path(&mur_home),
                    identity: identity.clone(),
                    key_version: profile.inner.identity.key_version,
                    now: Arc::new(chrono::Utc::now),
                })),
            ),
            (
                GIT_PUSH_STATUS,
                Arc::new(GitPushStatusTool::new(mur_common::git_push::status_dir(
                    &mur_home, &agent,
                ))),
            ),
            (
                GIT_PUSH_CANCEL,
                Arc::new(GitPushCancelTool::new(mur_common::git_push::cancel_dir(
                    agent_home,
                ))),
            ),
        ];
        for (name, exec) in tools {
            if resolve_tool_policy(&tools_policy, name) != ToolPolicy::Deny {
                tool_map.insert(name.to_string(), exec);
            }
        }
    }
    // Built-in open_item: available to every agent, unlike fleet_run. Writing
    // a line into a log the user reads is not a capability worth gating, and
    // the display already marks everything it produces as unverified. An
    // explicit Deny in the profile still wins.
    {
        use crate::tools::open_item::{OPEN_ITEM, OpenItemTool};
        use mur_common::agent::{ToolPolicy, resolve_tool_policy};
        if resolve_tool_policy(&tools_policy, OPEN_ITEM) != ToolPolicy::Deny {
            tool_map.insert(
                OPEN_ITEM.to_string(),
                Arc::new(OpenItemTool {
                    mur_home: mur_home.clone(),
                    agent_name: profile.inner.name.clone(),
                }),
            );
        }
    }
    // Built-in remind: an agent cannot create its own schedule — its entries
    // live in a `profile.yaml` the sandbox denies it — so this writes a
    // proposal into the agent home instead. Available like `open_item` rather
    // than gated: it writes a file nothing acts on until a person runs
    // `mur agent schedule accept`, and the alternative is what #1075 recorded,
    // a timed request landing in a list with no clock. An explicit Deny still
    // wins.
    {
        use crate::tools::remind::{REMIND, RemindTool};
        use mur_common::agent::{ToolPolicy, resolve_tool_policy};
        if resolve_tool_policy(&tools_policy, REMIND) != ToolPolicy::Deny {
            tool_map.insert(
                REMIND.to_string(),
                Arc::new(RemindTool {
                    agent_home: agent_home.to_path_buf(),
                }),
            );
        }
    }
    // Built-in co-watching (#3103). An explicit Deny still wins.
    for tool in crate::tools::watch::tools(&watch, profile.inner.entitlements.processes.vlc) {
        use mur_common::agent::{ToolPolicy, resolve_tool_policy};
        if resolve_tool_policy(&tools_policy, tool.name()) != ToolPolicy::Deny {
            tool_map.insert(tool.name().to_string(), tool);
        }
    }
    // Built-in fleet_propose (#2994): like remind, it writes a proposal into
    // the agent home that nothing acts on until `mur fleet proposal accept`.
    {
        use crate::tools::fleet_propose::{FLEET_PROPOSE, FleetProposeTool};
        use mur_common::agent::{ToolPolicy, resolve_tool_policy};
        if resolve_tool_policy(&tools_policy, FLEET_PROPOSE) != ToolPolicy::Deny {
            let tool = FleetProposeTool {
                mur_home: mur_home.clone(),
                agent_home: agent_home.to_path_buf(),
                agent_name: profile.inner.name.clone(),
            };
            tool_map.insert(FLEET_PROPOSE.to_string(), Arc::new(tool));
        }
    }
    // Built-in ssh_request (#2344): the one route to a new SSH host. For every
    // agent, SSH grant or not — an agent that does not know the route exists
    // is the failure it fixes. It writes a request file nothing acts on until
    // the user approves the card. An explicit Deny still wins.
    {
        use crate::tools::ssh_request::{SSH_REQUEST, SshRequestTool};
        if ssh_route {
            tool_map.insert(
                SSH_REQUEST.to_string(),
                Arc::new(SshRequestTool {
                    agent_home: agent_home.to_path_buf(),
                    facts: ssh_facts.clone(),
                }),
            );
        }
    }
    // Built-in browser_request (#2360, Q1): the one route to a site the
    // browser cannot use yet. Off unless `browser_setup.request_route` is on:
    // until a card can answer the request, the route is a dead end. When on,
    // every agent gets it, like ssh_request; an explicit Deny still wins, and
    // the prompt names it only when the tool is registered.
    let browser_route = crate::tools::browser_request::route_enabled(
        &boot_cfg.browser_setup,
        &profile.inner.entitlements.tools,
    );
    if browser_route {
        use crate::tools::browser_request::{BROWSER_REQUEST, BrowserRequestTool};
        tool_map.insert(
            BROWSER_REQUEST.to_string(),
            Arc::new(BrowserRequestTool {
                agent_home: agent_home.to_path_buf(),
            }),
        );
    }
    // Built-in remember (memory federation P2a): proactive capture of durable
    // user preferences/facts as agent-local Draft notes. Gated on the global
    // `memory.capture` config; an explicit Deny in the profile still wins.
    let memory_capture = boot_cfg.memory.capture;
    {
        use crate::tools::remember::{REMEMBER, RememberTool};
        use mur_common::agent::{ToolPolicy, resolve_tool_policy};
        use mur_common::config::CaptureMode;
        if memory_capture != CaptureMode::Off
            && resolve_tool_policy(&tools_policy, REMEMBER) != ToolPolicy::Deny
        {
            tool_map.insert(
                REMEMBER.to_string(),
                Arc::new(RememberTool {
                    mur_home: mur_home.clone(),
                    agent_name: profile.inner.name.clone(),
                    identity: identity.clone(),
                    skills: runtime_skills.clone(),
                    // The turn's session cwd, not the process cwd: a runtime
                    // process lives in the agent home, which is never a repo,
                    // so resolving there made every `scope: project` save
                    // degrade to user scope.
                    active_project: crate::tools::remember::session_project_resolver(
                        session_cwd.clone(),
                    ),
                }),
            );
            // Registered with `remember`, under the same capture gate: an agent
            // allowed to save memories should be able to read them back, and
            // one with capture off has none of its own to read.
            use crate::tools::recall::{RECALL, RecallTool};
            if resolve_tool_policy(&tools_policy, RECALL) != ToolPolicy::Deny {
                tool_map.insert(
                    RECALL.to_string(),
                    Arc::new(RecallTool {
                        skills: runtime_skills.clone(),
                    }),
                );
            }
        }
    }
    // In no particular order, and a different one in each process: the runner
    // sorts them by name when it takes them (`TaskRunner::set_tools`).
    let tools: Vec<Arc<dyn crate::tools::ToolExecutor>> = tool_map.into_values().collect();
    // Hot reload re-lists an edited MCP server at turn start; nothing to
    // refresh on an agent with none.
    let mcp_refresh = (!enabled_mcp.is_empty()).then(|| {
        Arc::new(
            crate::tools::refresh::McpRefresh::new(
                pool.clone(),
                Some(session_cwd.clone()),
                profile.inner.name.clone(),
                &tools,
            )
            .with_shadowed(shadowed_mcp)
            .with_status_file(agent_home.join(mur_common::agent::MCP_STATUS_FILE)),
        )
    });

    // Memory-capture directive (P2a): appended to the system prompt whenever
    // the remember tool is available, so the prompt contract and the tool's
    // presence never disagree. `ask` mode adds the confirm-first sentence.
    let system_prompt_with_memory: Option<String> = {
        use mur_common::config::CaptureMode;
        match memory_capture {
            CaptureMode::Off => profile.system_prompt.clone(),
            mode => {
                let mut p = profile.system_prompt.clone().unwrap_or_default();
                p.push_str(crate::tools::remember::MEMORY_DIRECTIVE);
                if mode == CaptureMode::Ask {
                    p.push_str(crate::tools::remember::MEMORY_DIRECTIVE_ASK);
                }
                Some(p)
            }
        }
    };

    // MUR's signature on PRs/commits this agent publishes. Appended here, beside
    // the memory directive, for the same reason: `config.yaml` is already loaded
    // on this path, so one source of truth feeds the prompt. Skill bodies cannot
    // do it — `skill::loader::load_all` reads them verbatim, with no template
    // expansion, so a signature written into skill markdown could never track
    // this config.
    let system_prompt_with_memory: Option<String> = {
        match attribution_fragment(
            &boot_cfg.attribution,
            profile.inner.entitlements.processes.spawn.mode,
        ) {
            None => system_prompt_with_memory,
            Some(frag) => {
                let mut p = system_prompt_with_memory.unwrap_or_default();
                p.push_str(&frag);
                Some(p)
            }
        }
    };

    // #2344: the SSH section, read after the seal recorded the proxy state.
    let system_prompt_with_memory = match crate::tools::ssh_request::prompt_section(
        &ssh_facts,
        ssh_route,
        mur_common::ssh_proxy_status::read(agent_home).as_ref(),
        ssh.as_ref().and_then(|s| s.client.as_ref()),
    ) {
        Some(section) => {
            let mut p = system_prompt_with_memory.unwrap_or_default();
            p.push_str(&section);
            Some(p)
        }
        None => system_prompt_with_memory,
    };

    // #2360: the browser route, only when the tool is registered (D4).
    let system_prompt_with_memory = if browser_route {
        let mut p = system_prompt_with_memory.unwrap_or_default();
        p.push_str(&crate::tools::browser_request::prompt_section());
        Some(p)
    } else {
        system_prompt_with_memory
    };

    // P3: gate B's memory — settled chat-gate decisions, signed by this agent.
    let decision_store: Arc<dyn crate::hitl::store::DecisionStore> =
        Arc::new(crate::hitl::store::ChannelDecisionStore::new(
            mur_home.clone(),
            profile.inner.name.clone(),
            identity.clone(),
            profile.inner.identity.key_version,
        ));
    // One configuration chain, fed by either track. Split out so the CLI
    // branch below cannot drift from the in-process one: a runner missing its
    // tools policy would spawn a CLI whose calls arrive unpoliced.
    let scratch_dir = crate::agent_paths::agent_scratch_dir(agent_home).ok();
    // Per-call usage (`Event::LlmCall`) goes to the same writer as the hook
    // spans. Cloned because the routing path below consumes `telemetry`.
    let llm_telemetry = telemetry.clone();
    // Layer 3, built once and shared by both tracks: a spawned CLI's tool
    // calls come back through the same gate. A ref that does not build is
    // logged and left off — off means the static tier, the pre-B behaviour.
    let intent = super::intent_boot::intent_checker(profile, &mur_home, llm_telemetry.clone());
    // #2951: probed once here; each request then asks it for its turn.
    let retrieve_routes = crate::hooks::builder::retrieve_routes(&profile.inner, agent_home);
    let build_base = |base: TaskRunner| {
        let base = base.with_retrieve_routes(retrieve_routes.clone());
        let base = match &intent {
            Some(c) => base.with_intent_checker(c.clone()),
            None => base,
        };
        let base = match &mcp_refresh {
            Some(r) => base.with_mcp_refresh(r.clone()),
            None => base,
        };
        crate::supervisor_runner::build_runner(
            base.with_llm_telemetry(llm_telemetry.clone(), entry.provider.clone())
                .with_scratch_dir(scratch_dir.clone())
                // at-mention §3.4: channel turns, cache beside the task-id
                // store, waiting cap from config.yaml `mention:` (S3).
                .with_channel_conversations(
                    mur_home.clone(),
                    Some(agent_home.join("conversations")),
                    boot_cfg.mention.conversation_max_waiting,
                )
                .with_retract_signer(identity.clone(), profile.inner.identity.key_version),
            system_prompt_with_memory.clone(),
            runtime_skills.clone(),
            skills_cfg.clone(),
            memory_cfg.clone(),
            Some(Arc::new(hook_chain.clone())),
            Some(hook_ctx.clone()),
            Some(hook_cancel.clone()),
            pending_approvals.clone(),
            notifier.clone(),
            hitl_timeout_secs,
            profile.inner.hitl.autonomy.unwrap_or_default(),
            tools.clone(),
            tools_policy.clone(),
            limits,
            profile.inner.effort,
            Some(agent_home.join("conversations")),
            entry.context_window,
            profile.inner.name.clone(),
            Some(decision_store.clone()),
            Some(secrets.clone()),
            Some((session_cwd.clone(), cwd_roots.clone())),
            Some(bash_jobs.clone()),
            Some(project_instructions.clone()),
            sandbox_enforcing,
        )
    };
    // The CLI track short-circuits here: a spawned CLI owns the loop, so there
    // is no `LlmClient` to build and the routing below has nothing to route.
    // Its tools are the same ones — they reach the CLI through the shim.
    if let Some(backend) = mur_common::cli_backend::from_provider(&entry.provider) {
        let r = build_base(cli_track_runner(
            backend,
            &profile.inner.transport.socket.bind,
        ));
        return Ok((r, None, Some(pool.clone()), None));
    }

    let build = |client: Arc<dyn LlmClient>| {
        let r = build_base(TaskRunner::with_llm(client.clone()));
        (r, Some(client), Some(pool.clone()))
    };

    // Model-switch: load the global config, resolve the ordered candidate refs
    // (per-agent overrides global) and decide single-client vs routing-aware
    // fallback chain. With no `models:` config, no per-agent chain/routing and
    // Smart off (the default), `needs_routing_client` is false — the exact
    // single-model path below runs unchanged (byte-for-byte with the
    // pre-Task-7 behaviour).
    let switch_cfg = boot_cfg.models.clone();
    let routing = profile.inner.effective_routing(&switch_cfg);
    let smart = profile.inner.effective_smart(&switch_cfg);
    let refs = mur_common::model::resolve_model_refs(&profile.inner, &switch_cfg, None);

    if !needs_routing_client(refs.len(), routing.enabled, smart.enabled) {
        // Nothing configured (no chain, no routing) → today's exact single-model
        // path on the SAME `entry` resolved above via `resolve_model_entry`, no
        // FallbackLlmClient wrapper.
        return Ok(
            match crate::llm::client_builder::build_client_from_entry(&entry, profile, &mur_home) {
                Ok(client) => {
                    // Stamp the registry key so spend accounting prices the
                    // entry that answered, not a guess from its provider name.
                    let client = match profile.inner.model_ref.as_deref() {
                        Some(key) => crate::llm::keyed::KeyedLlmClient::wrap(client, key),
                        None => client,
                    };
                    // Hot-switch seam (murmur /model): wrap the client so
                    // `model/set` can replace it between turns, and hand the
                    // dispatcher a per-ref builder that reuses the exact boot
                    // construction path (fresh registry lookup + same profile).
                    let switchable = crate::llm::switchable::SwitchableLlmClient::new(client);
                    let profile_for_switch = profile.clone();
                    let mur_home_for_switch = mur_home.clone();
                    let build_client: crate::llm::fallback::ClientFactory =
                        Box::new(move |model_ref: &str| {
                            let reg = mur_common::model::ModelRegistry::load_from(
                                &mur_common::model::ModelRegistry::default_path()?,
                            )?;
                            let entry = reg.models.get(model_ref).cloned().ok_or_else(|| {
                                anyhow::anyhow!("model_ref {model_ref:?} not in registry")
                            })?;
                            crate::llm::client_builder::build_client_from_entry(
                                &entry,
                                &profile_for_switch,
                                &mur_home_for_switch,
                            )
                            .map(|c| crate::llm::keyed::KeyedLlmClient::wrap(c, model_ref))
                        });
                    let handle = Arc::new(crate::llm::switchable::ModelSwitchHandle {
                        switchable: switchable.clone(),
                        build_client,
                    });
                    let (r, c, p) = build(switchable as Arc<dyn LlmClient>);
                    (r, c, p, Some(handle))
                }
                Err(e) => {
                    // A `guarded_http` build failure is a real error unrelated to
                    // provider support — pre-Task-7 this was a hard `?` straight
                    // out of this function, before the provider dispatch even
                    // ran. `local`/`ollama` have no arm below, so without this
                    // check such a failure would fall through to `other` and get
                    // mislabeled "unsupported model provider". Propagate it
                    // directly instead, restoring the original semantic.
                    if e.downcast_ref::<crate::llm::client_builder::GuardedHttpBuildError>()
                        .is_some()
                    {
                        return Err(e);
                    }
                    match entry.provider.as_str() {
                        // A configured provider whose client would not build is
                        // broken, not a stub: say so in every reply rather than
                        // parroting the user back (same rule as `other` below).
                        "anthropic" | "openai" => {
                            error!(provider = %entry.provider, error = %e, "model client unavailable — replying with a misconfiguration notice instead of echo");
                            (
                                Arc::new(TaskRunner::new_stub_misconfigured(
                                    client_build_failure_notice(
                                        &profile.inner.name,
                                        &entry.provider,
                                        &e,
                                    ),
                                )),
                                None,
                                Some(pool.clone()),
                                None,
                            )
                        }
                        // A DELIBERATE `provider: echo` — the test stub. This
                        // arm means the user asked for a parrot, and only that.
                        "echo" => (
                            Arc::new(TaskRunner::new_stub_echo()),
                            None,
                            Some(pool.clone()),
                            None,
                        ),
                        UNRESOLVED_PROVIDER => (
                            Arc::new(TaskRunner::new_stub_misconfigured(no_model_notice(
                                &profile.inner.name,
                                unresolved
                                    .as_deref()
                                    .unwrap_or("model reference did not resolve"),
                            ))),
                            None,
                            Some(pool.clone()),
                            None,
                        ),
                        other => {
                            // A real provider was configured but this runtime ships no client for
                            // it (e.g. `deepseek`). Do NOT silently echo — that looks alive but
                            // parrots input. Surface the misconfiguration in the logs AND in every
                            // chat reply so the user sees exactly what to change.
                            let msg = format!(
                                "⚠️ This agent's model provider '{other}' is not supported by the \
                         MUR runtime (supported: local, ollama, anthropic, openai). \
                         Update the agent's model to a supported provider in ~/.mur/models.yaml."
                            );
                            error!(provider = %other, "unsupported model provider — replying with misconfiguration notice instead of echo");
                            (
                                Arc::new(TaskRunner::new_stub_misconfigured(msg)),
                                None,
                                Some(pool.clone()),
                                None,
                            )
                        }
                    }
                }
            },
        );
    }

    // Chain and/or routing configured → routing-aware fallback client, behind
    // the same hot-switch seam as the single-model path (`chain_switch_handle`).
    // Reusable per-ref client builder: model_ref -> Arc<dyn LlmClient>.
    // Reuses a fresh registry lookup (resolve_model_entry keys off
    // profile.model_ref; here we resolve an explicit candidate ref) +
    // build_client_from_entry (Step 1). Send + Sync: captures only a cloned
    // Profile and a cloned PathBuf.
    let profile_for_chain = profile.clone();
    let mur_home_for_chain = mur_home.clone();
    let build_one: RefClientBuilder = Arc::new(move |model_ref: &str| {
        let reg = mur_common::model::ModelRegistry::load_from(
            &mur_common::model::ModelRegistry::default_path()?,
        )?;
        let candidate_entry = reg
            .models
            .get(model_ref)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("model_ref {model_ref:?} not in registry"))?;
        crate::llm::client_builder::build_client_from_entry(
            &candidate_entry,
            &profile_for_chain,
            &mur_home_for_chain,
        )
    });
    let (switchable, build_client) =
        chain_switch_handle(profile.inner.clone(), switch_cfg, telemetry, build_one);
    let handle = Arc::new(crate::llm::switchable::ModelSwitchHandle {
        switchable: switchable.clone(),
        build_client,
    });
    let (r, c, p) = build(switchable as Arc<dyn LlmClient>);
    Ok((r, c, p, Some(handle)))
}
