//! Pre-seal setup: bundled MCP refresh, sandbox grants, egress proxy,
//! secret resolution, and the B1 sandbox seal itself. Everything here must
//! run while `~/.mur` is still reachable; the seal is the last step.
//!
//! Two halves, split by the tokio runtime (GHSA-j8mv-27gx-x7xj):
//!
//! - [`prepare_and_seal`] is synchronous and runs before `main` builds the
//!   runtime. On Linux, Landlock's `restrict_self` confines only the calling
//!   thread and its *future* children; a worker thread that already exists
//!   stays unconfined, and so does every `bash` child it spawns. Sealing
//!   first means every runtime thread is created by a sealed thread. Sockets
//!   it needs open before the seal are opened with std, not tokio.
//! - [`start_after_seal`] runs inside the runtime and turns those sockets
//!   into served tokio listeners.
//!
//! Helper threads started here (bounded keychain probes) must stay leaf
//! threads: they may block, but must never spawn a child or a thread, since
//! they are not confined.

use super::bootstrap::keychain_resolve_timeout;
use crate::profile::Profile;
use std::path::Path;
use std::sync::Arc;
use tracing::{info, warn};

/// What the synchronous pre-seal phase hands to [`start_after_seal`]: the
/// sockets it opened, not yet driven by any runtime.
pub(super) struct PreSeal {
    egress_proxy: Option<(
        crate::sandbox::egress_proxy::EgressProxyHandle,
        crate::sandbox::egress_proxy::EgressAcceptLoop,
    )>,
    secrets: Arc<crate::secrets::SecretVault>,
    approval_token: Option<String>,
    sandbox_record: Option<mur_common::agent::SandboxRecord>,
    #[cfg(unix)]
    ssh_upstream: Option<super::ssh_proxy_boot::PreSealUpstream>,
    #[cfg(unix)]
    ssh_dedicated: Option<super::private_agent::PreSealDedicated>,
    ssh_proxy: mur_common::ssh_proxy_status::SshProxyStatus,
    pin_trust: crate::ssh_proxy::policy::PinTrust,
    webhook_secret: Option<secrecy::SecretString>,
}

/// What the pre-seal phase hands back to `entrypoint`.
pub(super) struct Sealed {
    pub(super) egress_proxy: Option<crate::sandbox::egress_proxy::EgressProxyHandle>,
    pub(super) secrets: Arc<crate::secrets::SecretVault>,
    pub(super) approval_token: Option<String>,
    pub(super) sandbox_record: Option<mur_common::agent::SandboxRecord>,
    /// The ssh-agent proxy socket and O2 client env, when the proxy is running.
    pub(super) ssh_child: Option<crate::tools::bash_env::SshChild>,
    /// The proxy's approval gate, filled by the supervisor once its HITL
    /// channel is built. `Some` exactly when the proxy is running.
    pub(super) ssh_gate: Option<SshGateSlot>,
    /// The webhook's HMAC secret, read before the seal (#2930). `Some`
    /// exactly when the webhook transport is enabled.
    pub(super) webhook_secret: Option<secrecy::SecretString>,
}

/// What the supervisor needs to fill the proxy's approval gate.
pub(super) struct SshGateSlot {
    pub(super) slot: Arc<crate::ssh_proxy::gate::GateSlot>,
    /// The proxy is audit-only for this agent (spec: the prompt says so).
    pub(super) audit_only: bool,
}

/// Everything up to and including the seal. Synchronous, and must run before
/// any tokio runtime or other long-lived thread exists (module doc).
pub(super) fn prepare_and_seal(
    profile: &mut Profile,
    agent_home: &Path,
    mur_home: &Path,
    pin_trust: crate::ssh_proxy::policy::PinTrust,
) -> anyhow::Result<PreSeal> {
    // 3c. Self-heal MUR's own copy of the MCP server binary. When an enabled
    //     MCP server points at the bundled location (~/.mur/mcp-servers/...),
    //     refresh it from the mur-mcp-server shipped next to `mur` so it tracks
    //     the running version regardless of how mur was installed (brew/cargo/
    //     source). Done BEFORE the sandbox seals (needs write to ~/.mur) and
    //     before the MCP child is spawned. Best-effort: a non-media agent skips
    //     it entirely, and a failure leaves any existing copy in place.
    {
        let bundled = mur_common::exec::bundled_mcp_server_path();
        let uses_bundled = profile.inner.enabled_mcp_servers().iter().any(|e| {
            let c = std::path::Path::new(&e.command);
            // The command may be the absolute bundled path OR the bare binary
            // name (`mur-mcp-server`, e.g. from a capability install) — both
            // resolve to the bundled copy, so both should trigger the refresh.
            c == bundled || c.file_name() == bundled.file_name()
        });
        let mut bundled_refreshed = None;
        if uses_bundled {
            match mur_common::exec::ensure_bundled_mcp_server() {
                Ok(p) => {
                    info!(path = %p.display(), "ensured bundled mcp-server");
                    bundled_refreshed = Some(p);
                }
                Err(e) => warn!(
                    error = %e,
                    "could not refresh bundled mcp-server; using existing copy if present"
                ),
            }
        }

        // Re-pin the MCP servers MUR ships itself, whose trust anchor is "same
        // install as this runtime" rather than a hash recorded weeks ago: an
        // attacker who can swap one has already swapped the runtime. Without
        // this, every `mur` upgrade leaves the profile pinned to the previous
        // binary and B0 rule 6 (enforcing since #791) refuses to start the
        // agent after a routine upgrade. Third-party entries are untouched.
        //
        // Runs whether or not the bundled server was refreshed: a profile can
        // carry a first-party sibling (`mur-research-gateway`) and no
        // `mur-mcp-server` at all — that is exactly the deep-research worker
        // shape that crash-looped.
        match mur_common::mcp_first_party::current_install_dir() {
            Some(runtime_dir) => {
                if let Err(e) = crate::mcp_repin::repin_first_party_at_boot(
                    agent_home,
                    bundled_refreshed.as_deref(),
                    &runtime_dir,
                    &mut profile.inner,
                ) {
                    warn!(error = %e, "could not re-pin first-party MCP binaries");
                }
            }
            None => warn!(
                "could not locate this runtime's own directory; skipped first-party MCP re-pin"
            ),
        }
    }

    // B1: apply OS-level kernel sandbox based on profile entitlements.
    // Called AFTER profile load (needs entitlements) and AFTER grace cleanup.
    // BEFORE telemetry writer (its file I/O must be within sandbox bounds).
    // BEFORE on_startup hooks.
    // On platforms without Landlock/SBPL support, returns enforcing=false — B0 still applies.
    // Scratch retention (spec §Cleanup), strictly before `sandbox::apply`:
    // (1) ensure + prune here, (2) `from_entitlements` inside `apply` re-runs
    // the idempotent ensure and grants the path, (3) the seal. The agent
    // cannot alter this pass — it runs before its code does.
    prune_agent_scratch(agent_home, mur_home);

    let fail_closed = profile.inner.entitlements.fail_closed_on_sandbox_error;
    // The agent's local LLM ports (current model + every registry entry, so a
    // post-seal `/model` switch or autopick still reaches its endpoint) go
    // through the loopback carve-out, never the general `*:port` list.
    let llm_ports = crate::supervisor_runner::local_llm_ports(&profile.inner, mur_home);
    // Co-watching state is shared across agents, so an agent gets it only once
    // co-watching has been set up (vlc.json present). Never VLC's port: agents
    // reach VLC through its broker (#3103).
    //
    // We grant the WHOLE `~/.mur/runtime` directory (a sibling of agent_home), not
    // the individual files. The scheduler reads vlc.json, prunes snapshots, and
    // persists watch.json via temp-file + rename. Under Landlock a temp create +
    // rename needs directory-level rights (MAKE_REG/REFER) on the *parent* that a
    // per-file grant cannot confer, and path-beneath rules are silently skipped for
    // paths that don't exist at seal time (watch.json.tmp is transient). Granting
    // the existing directory is both necessary and sufficient on Landlock and
    // matches the macOS SBPL subpath grant — so co-watching works on both kernels,
    // not just macOS. (We create the dir first so the Landlock rule sticks.)
    let _ =
        std::fs::create_dir_all(mur_home.join(mur_track::snapshot_request::SNAPSHOT_REQUEST_DIR));
    // Codebase reindex wake-ups (post-commit hook in a sealed agent). Same
    // reason: exist before the seal so the inbox rule covers it on Landlock.
    let _ =
        std::fs::create_dir_all(mur_home.join(mur_common::reindex_request::REINDEX_REQUEST_DIR));
    if mur_common::media::load_runtime(mur_home).is_some() {
        let _ = std::fs::create_dir_all(mur_common::media::runtime_dir(mur_home));
    }
    ensure_read_grant_dirs(mur_home);
    ensure_write_grant_dirs(mur_home);
    let extra_write_paths = extra_write_paths(mur_home);
    // G1: the loopback egress proxy must exist BEFORE the sandbox seals so
    // its listener port can be carved into the kernel profile. Started
    // post-seal (the old order), the ephemeral port is unreachable to
    // sandboxed MCP children and every scoped egress grant is dead on
    // arrival — proven live 2026-07-09 (deep-research workers: zero
    // CONNECTs reached the proxy; standalone gateway fetch worked).
    let egress_proxy = if needs_egress_proxy(&profile.inner) {
        match crate::sandbox::egress_proxy::bind_egress_proxy(&profile.inner.name) {
            Ok(h) => {
                tracing::info!(addr = %h.0.addr, "egress proxy bound (pre-sandbox)");
                Some(h)
            }
            Err(e) => {
                tracing::warn!(
                    "egress proxy failed to start; scoped MCP servers will be unscoped: {e}"
                );
                None
            }
        }
    } else {
        None
    };
    // The vault that carries user-handed credentials for this process's whole
    // life: filled just below (pre-seal, because the keychain is unreachable
    // once the sandbox closes), then mutated live by `secret/set`.
    let secrets = Arc::new(crate::secrets::SecretVault::new());
    // Resolve provider secrets while the paths are still reachable.
    //
    // The client that needs them is built at `prepare_runtime` below — AFTER
    // the seal — so a `file:` ref inside `~/.mur/secrets/` (a denied credential
    // path) could not be read, and the caller fell through to a per-agent
    // Keychain lookup. On a real install both were broken at once, each hiding
    // the other (#866). Same ordering the identity keypair already relies on.
    //
    // Best-effort: a secret that will not resolve here is simply not cached,
    // and the later lookup fails exactly as it did before. Warn rather than
    // abort, because an agent with an unreachable secret still starts and its
    // other candidates may work.
    // A person just ran `mur agent start|restart`: a Keychain prompt raised
    // below can be answered, so wait for it longer (#2369). Taken once, so a
    // crash-loop respawn after this start is back to the short wait.
    let keychain_timeout = keychain_resolve_timeout(
        mur_common::secret::keychain_pending::take_attended(agent_home),
    );
    {
        let reg = mur_common::model::ModelRegistry::load_from(&mur_home.join("models.yaml"))
            .unwrap_or_default();
        let mut cached = 0usize;
        for entry in reg.models.values() {
            if let Some(r) = entry.secret.as_ref() {
                match mur_common::secret::cache_before_seal(r) {
                    Ok(()) => cached += 1,
                    Err(e) => warn!(
                        secret = %r,
                        error = %e,
                        "could not resolve a provider secret before sealing; it \
                         will be unreachable if its path is inside the sandbox's \
                         denied credential store"
                    ),
                }
            }
        }
        // Per-agent credentials too. These are NOT in models.yaml — the account
        // name is derived from the agent's name at resolve time
        // (`llm/anthropic.rs::from_agent_credentials`), so an entry with no
        // `secret:` of its own falls through to them. Missing this is why the
        // first cut of the pre-seal fix left that path still broken after an
        // upgrade.
        //
        // Absent credentials are the normal case (most agents use a model
        // secret), so a miss here is silent — only a resolvable one is cached.
        for key in ["ANTHROPIC_API_KEY", "OPENAI_API_KEY"] {
            let r = mur_common::secret::SecretRef::Keychain {
                service: "mur-agent".to_string(),
                account: format!("{}/{}", profile.inner.name, key),
            };
            if mur_common::secret::cache_before_seal(&r).is_ok() {
                cached += 1;
            }
        }

        // User-handed secrets (murmur `/secret`, `mur agent secret set`). The
        // names come from the profile because a keychain cannot be enumerated;
        // the values are resolved here, pre-seal, for the same reason as the
        // provider keys above. A value the vault will not hold (too short) is
        // skipped with a warning rather than failing startup — the CLI enforces
        // the same floor, so this only fires for a hand-written keychain item.
        for name in &profile.inner.secrets {
            use mur_common::secret::keychain_pending;
            // A previous start already timed out on this one and left a prompt
            // on screen. Probing again raises another; under a service-manager crash
            // loop that was dozens of dialogs (#1980). Skip until the user acts
            // (`/secret`, `mur agent secret`, `mur agent start|restart`).
            if keychain_pending::is_pending(agent_home, name) {
                // Name the agent: a bare `mur agent restart` is rejected, and a
                // named one refuses an agent with no running.lock, which is
                // where a crash loop leaves it — hence `start` as the fallback.
                warn!(
                    name,
                    agent = %profile.inner.name,
                    "skipping this secret: an earlier start is still waiting for \
                     keychain approval. Choose Always Allow (not Allow) in that \
                     prompt, then run `mur agent restart {0}` (or `mur agent \
                     start {0}` if it is stopped), or set it again with /secret",
                    profile.inner.name
                );
                continue;
            }
            let r = mur_common::secret::SecretRef::Keychain {
                service: crate::secrets::KEYCHAIN_SERVICE.to_string(),
                account: format!("{}/{}", profile.inner.name, name),
            };
            // Bounded, on its own thread. A keychain item this binary has not
            // been authorised for makes the OS raise a modal prompt, and the
            // read blocks until somebody clicks it — which on a headless or
            // login-time start is never. Unbounded, that hangs the agent
            // BEFORE the sandbox seals: not a failure, not a degraded start,
            // just a process that never becomes ready. Verified on a real
            // machine, which is the only place it reproduces: the provider
            // keys above never show it because they were authorised long ago.
            //
            // The orphaned thread is deliberate. It is parked in the OS call,
            // owns nothing this process needs, and is the price of not
            // hanging; the user answers the prompt (or does not) and the agent
            // comes up either way, one secret short until the next `/secret`.
            let (tx, rx) = std::sync::mpsc::channel();
            let probe = r.clone();
            // pre-seal leaf thread: must never spawn a child or a thread (not under Landlock; see supervisor::seal).
            std::thread::spawn(move || {
                let _ = tx.send(mur_common::secret::cache_before_seal(&probe));
            });
            match rx.recv_timeout(keychain_timeout) {
                Ok(Ok(())) => {
                    if let Some(v) = r.resolve_preseal_cached() {
                        use secrecy::ExposeSecret;
                        match secrets.set(name, v.expose_secret()) {
                            Ok(()) => cached += 1,
                            Err(e) => warn!(name, error = %e, "secret skipped"),
                        }
                    }
                }
                Ok(Err(e)) => warn!(
                    name,
                    error = %e,
                    "could not resolve a user secret before sealing; the agent \
                     will not have it until it is set again"
                ),
                Err(_) => {
                    warn!(
                        name,
                        timeout_secs = keychain_timeout.as_secs(),
                        "keychain did not answer for this secret in time — most likely \
                         an authorisation prompt nobody is there to click. Starting \
                         without it, and later starts will not ask again until you \
                         act: choose Always Allow (not Allow) and run `mur agent \
                         restart {0}` (or `mur agent start {0}` if it is stopped), \
                         or set it again from murmur with /secret",
                        profile.inner.name
                    );
                    if let Err(e) = mur_common::secret::keychain_pending::mark(agent_home, name) {
                        warn!(name, error = %e, "could not record the pending keychain prompt; the next start will ask again");
                    }
                }
            }
        }

        if cached > 0 {
            info!(cached, "provider secrets resolved before sandbox seal");
        }
    }

    // The live browser's profile key, for the same reason (#2369).
    super::browser_key::cache_before_seal(
        &super::browser_key::key_entries(&profile.inner),
        agent_home,
        &profile.inner.name,
        keychain_timeout,
    );

    // The research gateway's search-provider keys, for the same reason.
    super::research_keys::cache_before_seal(
        &profile.inner.enabled_mcp_servers(),
        mur_home,
        agent_home,
        &profile.inner.name,
        keychain_timeout,
    );

    // The webhook's HMAC secret, for the same reason (#2930). Unlike the
    // best-effort reads above, a miss fails the start: the webhook cannot
    // serve without it, and this is the error the post-seal read gave.
    let webhook_secret = super::webhook_secret::resolve_before_seal(profile, keychain_timeout)?;

    // The approval token lives in `secrets/`, which the seal below makes
    // unreadable — to this process too. Load (or create) it now. Failure is
    // not fatal: the agent still runs, and every allow is refused with a
    // message that says why, which is the safe direction.
    let approval_token = match mur_common::hitl::approval_token::load_or_create(mur_home) {
        Ok(t) => Some(t),
        Err(e) => {
            warn!(error = %e, "could not load the HITL approval token before sealing; approvals will be refused until restart");
            None
        }
    };

    // The egress proxy listens on 127.0.0.1 and children reach it through a
    // literal `HTTP_PROXY=http://…@127.0.0.1:<port>`, so IPv4 is enough; each
    // LLM port carries the family its base URL needs (#2541).
    let loopback_ports: Vec<crate::sandbox::LoopbackGrant> = egress_proxy
        .iter()
        .map(|(h, _)| crate::sandbox::LoopbackGrant::v4(h.addr.port()))
        .chain(llm_ports)
        .collect();
    let granted_digest =
        mur_common::agent::filesystem_grants_digest(&profile.inner.entitlements.filesystem);
    let granted_spawn_dirs_digest = Some(mur_common::agent::spawn_dirs_digest(
        &profile.inner.entitlements.processes.spawn.allowed_dirs,
    ));
    // ssh-agent proxy classification, strictly BEFORE the seal: the probe
    // child installs the agent's profile on itself, which macOS refuses inside
    // an already-sealed parent. Bounded by PROBE_TIMEOUT; never gates start.
    // Provisional: it is persisted and announced only after the seal below,
    // once we know whether this process is actually confined.
    let ssh_proxy = super::ssh_proxy_class::classify_before_seal(
        !profile.inner.entitlements.ssh.is_empty(),
        &crate::sandbox::build_policy(
            &profile.inner.entitlements,
            agent_home,
            &[],
            &loopback_ports,
            &extra_write_paths,
        ),
    );
    // The agent's dedicated key lives in `secrets/`, unreadable after the
    // seal. Its runtime-private ssh-agent starts now, reachable afterwards
    // only through the held connection the proxy routes to.
    #[cfg(unix)]
    let ssh_dedicated = super::ssh_proxy_boot::start_private_before_seal(
        mur_home,
        &profile.inner.name,
        &profile.inner.entitlements.ssh,
    )
    .pre;
    // ssh-agent proxy, O7 option A: the one upstream connection is made now,
    // while the upstream is still reachable; the seal below makes a new
    // connect impossible on a boundary platform. Never gates start.
    #[cfg(unix)]
    let ssh_upstream = super::ssh_proxy_boot::connect_before_seal(
        &profile.inner.entitlements.ssh,
        std::env::var_os(super::ssh_proxy_class::UPSTREAM_ENV)
            .map(std::path::PathBuf::from)
            .as_deref(),
    );
    // Lineage gates (ssh proxy, A2A accepts_from, shim tickets) read other
    // pids' `/proc/<pid>/stat`, which Landlock denies after the seal. The
    // oracle is started now so it stays unconfined; see its module doc.
    #[cfg(target_os = "linux")]
    crate::sandbox::ppid_oracle::install_before_seal();
    // Built once: the broker decision below and the installed seal must agree.
    let policy = crate::sandbox::build_policy(
        &profile.inner.entitlements,
        agent_home,
        &[],
        &loopback_ports,
        &extra_write_paths,
    );
    // Spec 2026-12-06 D2L: Linux PTYs come from a broker started now, while
    // `/dev/ptmx` is still openable; the seal never grants it by path.
    // The policy's `pty`, not the profile's: a user `fs_deny` may withhold it.
    let pty_broker = pty_broker_before_seal(policy.pty);
    #[cfg(unix)]
    if profile.inner.entitlements.processes.vlc {
        crate::sandbox::vlc_broker::install_before_seal(
            &crate::sandbox::vlc_broker::authorize::Grants {
                mur_home: mur_home.to_path_buf(),
                agent_home: agent_home.to_path_buf(),
                filesystem: profile.inner.entitlements.filesystem.clone(),
                outbound: profile.inner.entitlements.network.outbound.clone(),
            },
        );
    }
    #[cfg(unix)]
    if policy.pty {
        crate::sandbox::pty_lifeline::install();
    }
    let sandbox_record = match crate::sandbox::apply_built(&policy, agent_home) {
        Ok(status) => {
            if !status.enforcing && fail_closed {
                anyhow::bail!(
                    "B1 sandbox applied but not enforcing on this platform \
                     (enforcing=false) and fail_closed_on_sandbox_error=true; \
                     refusing to start unconfined. Set \
                     entitlements.fail_closed_on_sandbox_error: false in the \
                     profile to allow advisory-only mode."
                );
            }
            tracing::info!(
                platform = %status.platform,
                effective_abi = ?status.effective_abi,
                enforcing = status.enforcing,
                dropped = status.dropped.len(),
                "B1 sandbox applied"
            );
            Some(mur_common::agent::SandboxRecord {
                enforcing: status.enforcing,
                mode: status.platform,
                granted_digest,
                granted_spawn_dirs_digest,
                dropped: status.dropped,
                pty_broker,
            })
        }
        Err(e) => {
            // E2 (#1875): not a sandbox malfunction but a profile that could
            // move the channel heads. Advisory-only would run it with MORE
            // access than the profile, so `fail_closed_on_sandbox_error: false`
            // must not excuse it.
            if crate::sandbox::protected::is_refusal(&e) {
                return Err(e);
            }
            if fail_closed {
                return Err(e.context(
                    "B1 sandbox::apply failed and fail_closed_on_sandbox_error=true; \
                     refusing to start. Set entitlements.fail_closed_on_sandbox_error: \
                     false in the profile to allow advisory-only mode.",
                ));
            }
            tracing::warn!(error = %e, "B1 sandbox::apply failed; running advisory-only (B0 remains active)");
            // No policy was installed, so there is nothing to have dropped.
            // `enforcing: false` is the finding here, and it subsumes the rest:
            // the agent has MORE access than its profile grants, not less.
            Some(mur_common::agent::SandboxRecord {
                enforcing: false,
                mode: "advisory-only".into(),
                granted_digest,
                granted_spawn_dirs_digest,
                dropped: Vec::new(),
                pty_broker,
            })
        }
    };

    Ok(PreSeal {
        egress_proxy,
        secrets,
        approval_token,
        sandbox_record,
        #[cfg(unix)]
        ssh_upstream,
        #[cfg(unix)]
        ssh_dedicated,
        ssh_proxy,
        pin_trust,
        webhook_secret,
    })
}

/// The post-seal half: inside the runtime, every thread of which was created
/// by the sealed thread. Starts the listeners [`prepare_and_seal`] bound.
pub(super) async fn start_after_seal(
    pre: PreSeal,
    profile: &Profile,
    agent_home: &Path,
    mur_home: &Path,
    identity: &mur_common::identity::AgentIdentity,
) -> anyhow::Result<Sealed> {
    let PreSeal {
        egress_proxy,
        secrets,
        approval_token,
        sandbox_record,
        #[cfg(unix)]
        ssh_upstream,
        #[cfg(unix)]
        ssh_dedicated,
        ssh_proxy,
        pin_trust,
        webhook_secret,
    } = pre;
    let egress_proxy = match egress_proxy {
        Some((handle, accept)) => match accept.spawn() {
            Ok(()) => {
                tracing::info!(addr = %handle.addr, "egress proxy serving");
                Some(handle)
            }
            Err(e) => {
                // The port is carved into the seal already; with no loop
                // behind it, scoped servers' dials fail closed (refused).
                tracing::warn!(
                    "egress proxy failed to start serving; scoped MCP servers' network access will be refused: {e}"
                );
                None
            }
        },
        None => None,
    };
    // The probe proved its child was confined, not this process: settle the
    // classification against the sandbox we really got, then record it.
    let ssh_proxy = super::ssh_proxy_class::finalize(
        agent_home,
        ssh_proxy,
        sandbox_record.as_ref().is_some_and(|r| r.enforcing),
    );
    // Same facts on the agent's channel (plan Task 1.5). Best-effort: the log
    // line and the status file already carry them, so a busy store must not
    // fail the start. The channel grant survives the seal (see
    // `mur_channel::anchor`), as the HITL store relies on too.
    let signer = super::start_notice::Signer {
        mur_home,
        agent: &profile.inner.name,
        identity,
        key_version: profile.inner.identity.key_version,
    };
    if let Err(e) = super::start_notice::append_ssh_proxy(&signer, &ssh_proxy) {
        warn!(error = %e, "could not post the ssh-agent proxy classification to the agent's channel");
    }

    // Listener after the seal, in the agent's own home. Refusals reach the
    // agent's channel through the same start-notice channel.
    #[cfg(unix)]
    let (ssh_auth_sock, ssh_gate) = match ssh_upstream {
        Some(upstream) => {
            let sink = crate::ssh_proxy::refusal::RefusalSink::new(Some(agent_home.to_path_buf()))
                .with_channel(super::start_notice::refusal_poster(&signer));
            let slot = Arc::new(crate::ssh_proxy::gate::GateSlot::default());
            let sock = super::ssh_proxy_boot::start_after_seal(super::ssh_proxy_boot::StartArgs {
                agent_home,
                agents_dir: mur_home.join("agents"),
                ent: &profile.inner.entitlements.ssh,
                pin_trust,
                upstream: upstream.adopt(),
                dedicated: ssh_dedicated.and_then(|d| d.adopt()),
                sink,
                marks: crate::ssh_proxy::mark::MarkSink::new(super::start_notice::mark_poster(
                    &signer,
                )),
                approvals: slot.clone(),
            })
            .await;
            let gate = sock.as_ref().map(|_| SshGateSlot {
                slot,
                audit_only: ssh_proxy.state
                    == mur_common::ssh_proxy_status::SshProxyState::AuditOnly,
            });
            (sock, gate)
        }
        None => (None, None),
    };
    // O2: real ssh from the dirs the seal grants exec on, not the inherited PATH.
    #[cfg(unix)]
    let ssh_child = ssh_auth_sock.map(|sock| crate::tools::bash_env::SshChild {
        sock,
        client: o2_client(agent_home),
    });
    #[cfg(not(unix))]
    let (ssh_child, ssh_gate) = {
        let _ = pin_trust;
        (None, None)
    };

    Ok(Sealed {
        egress_proxy,
        secrets,
        approval_token,
        sandbox_record,
        ssh_child,
        ssh_gate,
        webhook_secret,
    })
}

#[cfg(unix)]
fn o2_client(agent_home: &Path) -> Option<crate::tools::ssh_client_env::SshClientEnv> {
    let user_home = dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("/"));
    let dirs = crate::sandbox::search_dirs::spawn_search_dirs(&user_home);
    let c = crate::tools::ssh_client_env::SshClientEnv::resolve(agent_home, &dirs);
    if c.is_none() {
        warn!(
            "no usable ssh in the exec dirs: bash children get SSH_AUTH_SOCK without pinned ssh settings"
        );
    }
    c
}

/// Whether this agent's PTY broker is serving: `None` where no broker
/// applies (no `pty` grant, or macOS, where D2 lets the agent call `openpty`
/// itself), `Some(false)` when Linux needed one and it did not start.
fn pty_broker_before_seal(pty: bool) -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        pty.then(|| crate::sandbox::pty_broker::install_before_seal(true))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pty;
        None
    }
}

/// Whether any MCP server this agent will spawn needs the loopback egress
/// proxy. Over `enabled_mcp_servers`, so a Hub GUI entry (#2533) never binds
/// a proxy it would not use.
fn needs_egress_proxy(profile: &mur_common::AgentProfile) -> bool {
    mur_common::agent::entries_need_egress(&profile.enabled_mcp_servers())
}

/// Directories outside `agent_home` that every sealed agent may write, beyond its
/// profile entitlements. One function for the seal and for `mur git-push doctor`, so the
/// two cannot disagree about what an agent can write.
///
/// Pure: it creates nothing. The seal creates the directories first so the Landlock
/// rule sticks.
///
/// - `<mur_home>/inbox/…`: the sleep cycle drops signed snapshot requests and flushed
///   outbox signals there, and the post-commit hook drops codebase reindex wake-ups.
///   The inbox is an attacker-writable surface. The invariant that keeps this grant
///   from widening a trust boundary: every inbox consumer either verifies a signature
///   before acting, or reads no attacker-controlled content at all (reindex wake-ups
///   are never opened — the daemon only counts and unlinks them, then decides what
///   is stale on its own). A new inbox consumer must hold to one of the two.
/// - Co-watching: the whole `<mur_home>/runtime` directory (a per-file grant cannot
///   confer the directory-level rights a temp-file + rename needs under Landlock) and the
///   VLC snapshot dir, which `vlc.json` may point elsewhere. Gated on `vlc.json` existing.
/// - `<mur_home>/locks/cargo`: the cross-agent cargo slot files (#2737). The runtime
///   flocks them itself after the seal; without this grant every slot open failed and
///   builds ran unthrottled. Only the slot dir: the rest of `locks/` stays out of reach.
pub fn extra_write_paths(mur_home: &Path) -> Vec<std::path::PathBuf> {
    let mut paths = vec![
        mur_home.join("inbox"),
        crate::tools::bash_cargo_slot::slot_dir(mur_home),
    ];
    if let Some(vlc) = mur_common::media::load_runtime(mur_home) {
        paths.push(mur_common::media::runtime_dir(mur_home));
        paths.push(vlc.snapshot_dir);
    }
    paths
}

/// Central-store directories whose read grant is existence-checked
/// (`SandboxPolicy::from_entitlements`) and which the CLI may create for the
/// first time while the agent is already running. Landlock takes no new rule
/// after the seal, so a directory that is missing now stays unreadable until
/// restart. Create them first. The grant is read-only; the CLI writes.
///
/// - Global limits (#1794): otherwise a user who has not yet run
///   `mur limits --global` gets no grant, and their first edit is invisible
///   until restart.
/// - The shared skill store: otherwise the first `mur skill install` on a
///   machine that has never had a shared skill reads EACCES from `skills/get`
///   until restart.
fn ensure_read_grant_dirs(mur_home: &Path) {
    for dir in [
        mur_common::limits::global_limits_dir(mur_home),
        mur_common::skill::global_skills_root(mur_home),
    ] {
        let _ = std::fs::create_dir_all(dir);
    }
}

/// Directories [`extra_write_paths`] grants that nothing else creates before the
/// seal. Landlock skips a path-beneath rule for a path absent at seal time, so a
/// missing one stays unwritable until restart.
fn ensure_write_grant_dirs(mur_home: &Path) {
    let _ = std::fs::create_dir_all(crate::tools::bash_cargo_slot::slot_dir(mur_home));
}

/// Create the agent's scratch dir and drop entries past `scratch.retention_days`.
/// Skipped (already-logged helper error) when the path cannot be derived.
fn prune_agent_scratch(agent_home: &Path, mur_home: &Path) {
    let Ok(dir) = crate::agent_paths::agent_scratch_dir(agent_home) else {
        return;
    };
    if let Err(e) = crate::agent_paths::ensure_scratch_dir(&dir) {
        tracing::warn!(dir = %dir.display(), error = %e, "scratch dir not created; prune skipped");
        return;
    }
    let days = mur_common::config::Config::load_or_default(&mur_home.join("config.yaml"))
        .scratch
        .retention_days;
    let retention = std::time::Duration::from_secs(u64::from(days) * 86_400);
    let r = crate::agent_paths::prune::prune_scratch(&dir, retention, std::time::SystemTime::now());
    tracing::info!(
        dir = %dir.display(), retention_days = days,
        removed = r.removed, kept = r.kept, errors = r.errors,
        "scratch prune"
    );
}

#[cfg(test)]
#[path = "seal_tests.rs"]
mod tests;
