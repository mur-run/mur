use super::*;

impl SandboxPolicy {
    pub fn from_entitlements(ent: &Entitlements, agent_home: &Path) -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
        let expand = expand_entitlement_path;
        // Every grant discarded below is recorded, not just warned about: a
        // WARN in a 30MB log is not an answer to "what can this agent write".
        let mut dropped: Vec<mur_common::agent::DroppedGrant> = Vec::new();

        // USER-DECLARED read/write entitlement paths are existence-checked at
        // profile-build time and dropped (fail-closed, warned) if missing.
        // Rationale (Issue 16): a `fs_write`/`fs_read` entry that names a
        // nonexistent path (e.g. a removed git worktree) still gets emitted
        // as an ordinary SBPL `subpath` grant with no existence requirement,
        // so `sandbox_init_with_parameters` accepts it silently — but the
        // resulting unresolvable grant was observed to destabilize *other*
        // unrelated `file-write*` checks under the same compiled policy
        // (30s tool-call hangs, not EPERM, until the agent restarts with the
        // dead path recreated or removed from entitlements). Mirrors the
        // fail-closed discipline `resolve_binary_path`/`is_executable_file`
        // already apply to `spawn_allowed_paths` below.
        let fs_read: Vec<PathBuf> = ent
            .filesystem
            .read
            .iter()
            .map(|s| expand(s))
            .filter(|p| {
                if std::fs::metadata(p).is_ok() {
                    true
                } else {
                    tracing::warn!(
                        path = %p.display(),
                        "filesystem read entitlement path does not exist on disk; \
                         agent will NOT have read access to it (dropping dead grant \
                         to avoid destabilizing the sandbox profile — Issue 16)"
                    );
                    dropped.push(mur_common::agent::DroppedGrant {
                        path: p.display().to_string(),
                        verb: "read".into(),
                        reason: "path does not exist on disk".into(),
                    });
                    false
                }
            })
            .collect();
        let fs_read = with_resolved_aliases(fs_read);
        // Drop any user-declared read grant that reaches the credential store
        // or a sibling's signing key, BEFORE anything else is added (#850).
        //
        // Only the user-declared set is partitioned: everything appended below
        // — the fleet_run carve-in, the runtime's own central-store reads, the
        // system paths — is chosen by this function and must never be dropped.
        // Partitioning the finished list instead would silently discard e.g.
        // `/private/tmp` whenever `mur_home` happens to nest under a system
        // read path, which is exactly what a test run surfaced.
        //
        // Landlock has no deny rule, so an overlapping grant cannot be carved
        // and is dropped whole, fail-closed. macOS reaches the same posture the
        // other way: it installs the grant and re-closes those paths with
        // `deny file-read*` clauses emitted after every allow (last-match-wins).
        let launch_chain = crate::sandbox::launch_chain::LaunchChain::new(agent_home);
        let (kept_reads, dropped_read_grants) =
            crate::sandbox::linux::partition_read_grants(&fs_read, &launch_chain);
        for p in &dropped_read_grants {
            tracing::warn!(
                path = %p.display(),
                "filesystem READ entitlement reaches the credential store or a \
                 sibling signing key; the whole grant is dropped (a protected \
                 path inside a grant cannot be carved out)"
            );
            dropped.push(mur_common::agent::DroppedGrant {
                path: p.display().to_string(),
                verb: "read".into(),
                reason: "reaches the credential store or a sibling signing key".into(),
            });
        }
        let mut fs_read = kept_reads;

        // Issue #004: a `git worktree` of a granted checkout lives OUTSIDE
        // that checkout, so no prefix grant can reach it and the user was
        // forced to re-grant the same repo under a second path.
        //
        // This must happen in the kernel policy too, not only in the
        // call-time tool gate: Landlock and SBPL are sealed once at startup
        // and cannot be asked a question later, so every worktree has to be
        // enumerated here. Aligning both layers is the point — a grant the
        // kernel allows but the tool gate refuses is the exact split that
        // sent an agent probing `/tmp` (see `for_file_tools`).
        //
        // Derived paths are appended to the POLICY only. They are never
        // written back to `profile.yaml`: an entitlement the user did not
        // type must not silently appear in the file they audit, and
        // recomputing each start means a pruned worktree loses access with no
        // stale grant left behind. `worktrees_of` already skips worktrees
        // missing from disk, keeping the Issue 16 no-dead-grants rule.
        //
        // `fs_deny` is deliberately NOT expanded this way — see
        // `tools::fs_policy::under_any_or_worktree`.
        for granted in fs_read.clone() {
            for wt in mur_common::worktree::worktrees_of(&granted) {
                if !fs_read.contains(&wt) {
                    tracing::debug!(
                        worktree = %wt.display(),
                        main = %granted.display(),
                        "granting read to a git worktree of a granted checkout (#004)"
                    );
                    fs_read.push(wt);
                }
            }
        }

        let fs_write: Vec<PathBuf> = ent
            .filesystem
            .write
            .iter()
            .map(|s| expand(s))
            .filter(|p| {
                if std::fs::metadata(p).is_ok() {
                    true
                } else {
                    tracing::warn!(
                        path = %p.display(),
                        "filesystem write entitlement path does not exist on disk; \
                         agent will NOT have write access to it (dropping dead grant \
                         to avoid destabilizing the sandbox profile — Issue 16)"
                    );
                    dropped.push(mur_common::agent::DroppedGrant {
                        path: p.display().to_string(),
                        verb: "write".into(),
                        reason: "path does not exist on disk".into(),
                    });
                    false
                }
            })
            .collect();
        let mut fs_write = with_resolved_aliases(fs_write);
        // fs_deny entries are kept verbatim even if the path doesn't exist:
        // dropping a dead deny entry would be fail-OPEN — if the path later
        // appears (mount, create, restore) the agent would silently regain
        // access we meant to permanently deny. Deny-side dead paths are
        // harmless (confirmed: no hang mechanism triggers off `fs_deny`).
        // A deny also gets its resolved alias, so a symlink cannot be used to
        // reach the target under a name the deny does not mention.
        let mut fs_deny: Vec<PathBuf> =
            with_resolved_aliases(ent.filesystem.deny.iter().map(|s| expand(s)).collect());
        // Snapshot BEFORE the self-protected files join: those are emitted by
        // the runtime, and any user grant reaching them is already dropped by
        // the launch chain with its own reason.
        let user_denies = fs_deny.clone();
        // #2582: kept verbatim even when missing, like `fs_deny` — dropping a
        // dead entry is fail-open once the path appears. Resolved alias too,
        // so a symlinked name cannot reach the protected tree unprotected —
        // resolved through the longest existing ancestor, so an entry that
        // does not exist yet still lands on the real tree.
        let fs_no_delete: Vec<PathBuf> =
            super::resolve_no_delete(ent.filesystem.no_delete.iter().map(|s| expand(s)).collect());

        // #2160: Landlock cannot carve a deny out of a grant, so on Linux a
        // user-declared grant overlapping a user deny is dropped whole,
        // fail-closed — the same rule as the launch chain. Done here, while
        // `fs_read`/`fs_write` still hold only user-declared (and worktree-
        // derived read) grants; runtime-owned grants are added below and are
        // never dropped. macOS carves with a trailing `deny` clause instead.
        if !DENY_CARVES_GRANTS {
            let self_home = launch_chain.agent_self_home().to_path_buf();
            let (r, dr) = partition_against_denies(fs_read, &user_denies, &self_home);
            record_deny_drops(&dr, "read", &mut dropped);
            fs_read = r;
            let (w, dw) = partition_against_denies(fs_write, &user_denies, &self_home);
            record_deny_drops(&dw, "write", &mut dropped);
            fs_write = w;
        }

        // Self-protection (issue #712): unconditionally deny the agent's own
        // SELF_PROTECTED_AGENT_FILES, even when a write grant covers them
        // (e.g. a broad grant on the agents root, or agent_home itself which
        // is force-granted just below). Without this, an agent can rewrite
        // its own entitlements and self-restart to apply them — the seal is
        // generated FROM the profile, so profile self-write defeats it. On
        // macOS the SBPL builder emits fs_deny after the write allows
        // (last-match-wins) so this beats any overlapping grant; Landlock
        // cannot express deny-within-allow, so the same paths are also
        // injected into the tool-level gate (`tools::fs_policy::for_file_tools`).
        for f in SELF_PROTECTED_AGENT_FILES {
            let p = agent_home.join(f);
            if !fs_deny.contains(&p) {
                fs_deny.push(p);
            }
        }

        // agent_home is always read+write — runtime cannot function without it.
        // (Its existence is a precondition of the runtime starting at all —
        // profile.yaml must already live there — so no create_dir_all needed.)
        if !fs_write.contains(&agent_home.to_path_buf()) {
            fs_write.push(agent_home.to_path_buf());
        }

        // The shared channel store (`<mur_home>/channels`) is runtime-owned: a
        // delegated agent appends its OWN signed reply there (peer-writes-own,
        // v3d-2). Always grant write regardless of the user's fs entitlement,
        // else `channel/delegate` self-reply silently fails on agents whose write
        // allowlist omits ~/.mur/channels (agent_home is <mur_home>/agents/<name>).
        if let Some(channels) = agent_home
            .parent()
            .and_then(|p| p.parent())
            .map(|m| m.join("channels"))
            && !fs_write.contains(&channels)
        {
            // Ensure the directory exists before granting it — same idiom as
            // the VLC `runtime_dir` precedent in supervisor/seal.rs. Unlike
            // user-declared entries, this path is runtime-owned so we create
            // it rather than drop the grant (Issue 16: a dead grant here
            // would destabilize other file-write* checks under this policy).
            let _ = std::fs::create_dir_all(&channels);
            fs_write.push(channels);
        }

        // `<mur_home>/open-items.jsonl` is the `open_item` built-in's only
        // write target. That tool's doc comment claimed an agent needs no
        // filesystem grant to use it, but nothing ever put the file in this
        // allowlist, so "record a todo" failed for every sandboxed agent —
        // and the failure surfaced as a bare `open <path>` with the errno
        // dropped, so the agent could only guess at the cause. Same
        // create-before-grant idiom as `channels`: an append-only log starts
        // out absent, and Landlock skips rules on paths that don't exist at
        // seal time.
        if let Some(items) = agent_home
            .parent()
            .and_then(|p| p.parent())
            .map(|m| m.join(mur_open_items::LOG_FILE))
            && !fs_write.contains(&items)
        {
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&items);
            fs_write.push(items);
        }

        // `<mur_home>/index` holds three things with very different trust
        // requirements: the channels read-model subdir (`index/channels/`,
        // channels.db + WAL/SHM), the `*.lance` retrieval stores, and
        // `capabilities.json` (which the daemon injects UNSIGNED into the
        // operator's Claude session on every SessionStart — a prompt-
        // injection surface). Only `index/channels/` is granted here: a
        // delegated agent's self-append refreshes channels.db's
        // `updated_at` row, and without this grant SQLite maps the denied
        // write to SQLITE_READONLY, so every peer-writes-own append reports
        // a false failure (G3, live fleet run 2026-07-09). The rest of
        // `index/` is deliberately excluded — sandboxed members must not be
        // able to write capabilities.json (it feeds that unsigned inject)
        // or the lance stores (they shape retrieval). Same create-before-
        // grant idiom as `channels` (Landlock skips rules on paths that
        // don't exist at seal time).
        if let Some(channel_index_dir) = agent_home
            .parent()
            .and_then(|p| p.parent())
            .map(|m| m.join("index").join("channels"))
            && !fs_write.contains(&channel_index_dir)
        {
            let _ = std::fs::create_dir_all(&channel_index_dir);
            fs_write.push(channel_index_dir);
        }

        // `<mur_home>/artifacts/<agent>` — where the system prompt's
        // output-locations rule (`task_runner::output_locations_rule`) tells
        // every agent to put reports, quarantined files and scratch output.
        // Nothing granted it, so an agent following its own instructions was
        // refused; on 2026-09-13 one then reached for `/tmp`, and that denial
        // withdrew `bash` for the rest of the turn. MUR telling an agent to
        // write somewhere it forbids is the same contradiction `PATH_FORMS`
        // exists to prevent, one layer down.
        //
        // Scoped to THIS agent's subdir, never `artifacts/` itself: every
        // other agent's output lives there, and a prompt-injected agent must
        // not be able to rewrite a sibling's report. Same create-before-grant
        // idiom as `channels` (Landlock skips rules on paths absent at seal
        // time, and the rule names `<run>` subdirs the agent creates itself).
        if let (Some(mur_home), Some(agent_name)) = (
            agent_home.parent().and_then(|p| p.parent()),
            agent_home.file_name(),
        ) {
            let mine = mur_home.join("artifacts").join(agent_name);
            if !fs_write.contains(&mine) {
                let _ = std::fs::create_dir_all(&mine);
                fs_write.push(mine);
            }
        }

        // `<mur_home>/compress-agents/<agent>` — this agent's own CCR store,
        // where its hook, its MCP children and its gateway requests offload.
        // Outside `agents/` on purpose: that tree is readable by every agent,
        // so a store there would be too. The launch chain denies the shared
        // store and the rest of `compress-agents/` (read AND write); this is
        // the one subtree carved back. Created before the grant, like
        // `artifacts/<agent>` above (Landlock skips paths absent at seal).
        if let Some(own) = mur_compress::store_path::store_dir_for_home(agent_home) {
            let _ = std::fs::create_dir_all(&own);
            if !fs_write.contains(&own) {
                fs_write.push(own);
            }
        }

        // Agent Shared Area: `<mur_home>/shared/<self>/` is writable and is
        // created here, before the seal, so the grant sticks (this is the
        // "runtime creates it at startup" step). The rest of `shared/` is
        // read-only: allow-default on macOS, the `fs_read` grant on Linux. An
        // agent with no valid name gets the read half only. Same helper as the
        // file-tool gate (`tools::fs_policy::for_file_tools`) so the two
        // cannot drift. Both dirs are forced to `0700`: every agent is this OS
        // user, other users on the machine get nothing. The root goes first
        // so `create_dir_all` for `<self>` does not leave it at the umask.
        if let Ok(shared) = crate::agent_paths::shared_root(agent_home) {
            // Created even for an agent that cannot write, so a Landlock read
            // rule has a path to attach to; best-effort like every grant.
            if let Err(e) = crate::agent_paths::ensure_private_dir(&shared) {
                tracing::warn!(path = %shared.display(), %e, "shared root not prepared");
            }
            if !fs_read.contains(&shared) {
                fs_read.push(shared);
            }
        }
        if let Some(mine) = crate::agent_paths::agent_shared_dir(agent_home) {
            if let Err(e) = crate::agent_paths::ensure_private_dir(&mine) {
                tracing::warn!(path = %mine.display(), %e, "shared dir not prepared");
            }
            if !fs_write.contains(&mine) {
                fs_write.push(mine);
            }
        }

        // `<mur_home>/tmp/<agent>` — the per-agent scratch dir children get
        // as `TMPDIR`. Path comes from `agent_paths` so this grant and the
        // file-tool gate (`tools::fs_policy::for_file_tools`) cannot drift.
        // Created `0700` before granting (Landlock skips absent paths). On
        // helper Err this is the ONE place that logs; the tool gate skips
        // silently so one fault is not reported twice.
        let scratch_dir = match crate::agent_paths::agent_scratch_dir(agent_home) {
            Ok(scratch) => {
                if let Err(e) = crate::agent_paths::ensure_scratch_dir(&scratch) {
                    tracing::warn!(path = %scratch.display(), %e, "scratch dir not prepared");
                }
                if !fs_write.contains(&scratch) {
                    fs_write.push(scratch.clone());
                }
                Some(scratch)
            }
            Err(e) => {
                tracing::error!(
                    agent_home = %agent_home.display(),
                    %e,
                    "scratch dir not granted"
                );
                None
            }
        };

        // fleet_run carve-ins (config-gated, deny-by-default): when THIS agent
        // is allowlisted in `~/.mur/config.yaml` `fleet_run.agents`, the
        // spawned `mur fleet run` / `mur deep-research` child (which inherits
        // this sandbox) needs the fleet-runner state dirs writable and the
        // `mur` binary spawnable. Gate lives in the global config — writable
        // by no agent — so a prompt-injected agent cannot widen it. Same
        // create-before-grant idiom as `channels` above. Reads need no grant
        // here (macOS reads are allow-default; the narrow read set for
        // Landlock is added to fs_read below alongside system paths).
        let mut fleet_run_enabled = false;
        if let (Some(mur_home), Some(agent_name)) = (
            agent_home.parent().and_then(|p| p.parent()),
            agent_home.file_name().and_then(|n| n.to_str()),
        ) && crate::tools::fleet_run::enabled_in(
            &mur_common::config::Config::load_or_default(&mur_home.join("config.yaml")).fleet_run,
            agent_name,
        ) {
            fleet_run_enabled = true;
            for dir in fleet_run_write_dirs(mur_home) {
                if !fs_write.contains(&dir) {
                    let _ = std::fs::create_dir_all(&dir);
                    fs_write.push(dir);
                }
            }
            // The pinned commander keys, as FILES: the fleet loop verifies
            // directives against them (`accepted_pubkeys`), and without a read
            // it runs ungoverned. Not the directory — that holds the private
            // key and `.env`. Existence-checked: Landlock skips a missing path
            // and pins a file grant to its inode, so a key pinned later needs
            // an agent restart (`mur commander pin` says so).
            let commander_pubs = launch_chain.commander_public_keys();
            for p in [mur_home.join("models.yaml"), mur_home.join("cache")]
                .into_iter()
                .chain(commander_pubs)
            {
                if std::fs::metadata(&p).is_ok() && !fs_read.contains(&p) {
                    fs_read.push(p);
                }
            }
            // Cross-router dispatch (#2116): a fleet routed by another agent
            // is handed to the daemon as a signed request in this inbox, and
            // the agent first checks the daemon's heartbeat. Both created
            // here, before the seal, so the rules stick (a grant on an absent
            // path is dropped). The heartbeat is a DIRECTORY read grant: the
            // daemon replaces the file by rename, and Landlock pins a file
            // grant to one inode. Writing a request authorizes nothing — the
            // daemon re-verifies the signature and every gate from config.
            let (inbox, heartbeat) = fleet_dispatch_dirs(mur_home);
            let _ = std::fs::create_dir_all(&inbox);
            if !fs_write.contains(&inbox) {
                fs_write.push(inbox);
            }
            let _ = std::fs::create_dir_all(&heartbeat);
            if std::fs::metadata(&heartbeat).is_ok() && !fs_read.contains(&heartbeat) {
                fs_read.push(heartbeat);
            }
        }

        // parallel_jobs (#2379): the built-in tool hands the run to the daemon
        // as a signed request in its own inbox, after checking the daemon's
        // heartbeat. Same gate the tool registers on, same reasoning as the
        // cross-router fleet inbox above: writing a request authorizes
        // nothing, the daemon re-verifies everything from config.
        if let (Some(mur_home), Some(agent_name)) = (
            agent_home.parent().and_then(|p| p.parent()),
            agent_home.file_name().and_then(|n| n.to_str()),
        ) && crate::tools::parallel_jobs::enabled_in(
            &mur_common::config::Config::load_or_default(&mur_home.join("config.yaml"))
                .parallel_jobs,
            agent_name,
        ) {
            let (inbox, heartbeat) = jobs_dispatch_dirs(mur_home);
            let _ = std::fs::create_dir_all(&inbox);
            if !fs_write.contains(&inbox) {
                fs_write.push(inbox);
            }
            // The daemon's run tree is READ only (`mur_job_status`, the run
            // log): the launch chain write-denies it on every backend.
            let state = jobs_dispatch_state_dir(mur_home);
            for dir in [heartbeat, state] {
                let _ = std::fs::create_dir_all(&dir);
                if std::fs::metadata(&dir).is_ok() && !fs_read.contains(&dir) {
                    fs_read.push(dir);
                }
            }
        }

        // The runtime's OWN central-store reads. macOS is allow-default so this
        // is a no-op there; on Linux Landlock is deny-by-default and WITHOUT
        // these the runtime cannot read its own configuration —
        // `Config::load_or_default` silently returns defaults (so the agent
        // runs on the wrong model), the compress hook never engages, and
        // `channel/delegate` cannot read a fleet definition. The failure is
        // silent in every case, which is why it went unnoticed.
        //
        // This is not a widening of the trust boundary: these are reads the
        // runtime already performs unconditionally, enumerated in the audit
        // (docs/superpowers/specs/2026-08-18-agent-read-confinement-audit.md
        // §7.1). Existence-checked like every other grant (Issue 16).
        //
        // The global limits scope is a DIRECTORY grant on purpose (#1794):
        // Landlock pins a file grant to the inode present at seal time, so
        // an atomic temp+rename edit of a granted FILE is unreadable after
        // the seal. Granting the parent directory keeps replaced files
        // visible — the same reason `profile.yaml` reloads under agent_home.
        // The supervisor creates it before the seal so the rule sticks; the
        // skill store is created there too, for the same reason.
        if let Some(mur_home) = agent_home.parent().and_then(|p| p.parent()) {
            for p in [
                mur_home.join("config.yaml"),
                mur_common::limits::global_limits_dir(mur_home),
                mur_home.join("compress.yaml"),
            ]
            .into_iter()
            // Fleet definitions: `channel/delegate` reads `fleet.yaml`. From
            // the same helper as the file tools' read gate (#2995), so
            // `read_file` admits exactly what `bash` can read here.
            .chain(crate::agent_paths::fleets_root(agent_home).ok())
            // The shared skill store: `skills/get` serves manifests from
            // it and the skill index hashes it. Since the seal moved
            // before the tokio runtime (GHSA-j8mv-27gx-x7xj) these reads
            // run sealed, so without the grant they fail with EACCES.
            //
            // Unlike its neighbours this one is not in audit §7.1, which
            // lists `skills/` as unread by the runtime.
            //
            // The "not a widening" above also holds for the runtime only:
            // Landlock is inherited, so every child the agent spawns
            // (`bash`, MCP servers) can read the store too. It holds
            // manifests and bundled scripts, no credentials; macOS has
            // always allowed the read. The supervisor creates the
            // directory before the seal, like the limits scope. The
            // file tools' read gate takes the same root from the same
            // helper (#2914), so `read_file` agrees with `bash`.
            //
            // No fallback on `Err`: a home the helper rejects gets no grant
            // here, exactly as the file tools' read gate grants nothing.
            .chain(crate::agent_paths::skills_root(agent_home).ok())
            {
                if std::fs::metadata(&p).is_ok() && !fs_read.contains(&p) {
                    fs_read.push(p);
                }
            }
        }

        // The media tools find the user's local model in the registry. It names
        // secrets but holds none. A file grant is pinned to its inode, so on
        // Linux a registry changed later is readable after an agent restart.
        if ent.processes.vlc
            && let Some(mur_home) = agent_home.parent().and_then(|p| p.parent())
        {
            let registry = mur_home.join("models.yaml");
            if std::fs::metadata(&registry).is_ok() && !fs_read.contains(&registry) {
                fs_read.push(registry);
            }
        }

        // Git push broker, agent-READ side (per-agent allowlist, off by default): the
        // registry the `git_push_request` tool resolves `repo_id` from, and this
        // agent's own status dir. Exactly these two — the rest of
        // `<mur_home>/git-push/` is broker-private. Writes stay denied by the
        // launch chain regardless. macOS is allow-default for reads; this is the
        // Landlock half. Existence-checked (Issue 16).
        if let (Some(mur_home), Some(agent_name)) = (
            agent_home.parent().and_then(|p| p.parent()),
            agent_home.file_name().and_then(|n| n.to_str()),
        ) && crate::tools::git_push::agent_enabled(mur_home, agent_name)
        {
            for p in [
                mur_common::git_push::registry_path(mur_home),
                mur_common::git_push::status_dir(mur_home, agent_name),
            ] {
                if std::fs::metadata(&p).is_ok() && !fs_read.contains(&p) {
                    fs_read.push(p);
                }
            }
        }

        // Peer PUBLIC key material (`identity.pub` + `rotations.jsonl`), so a
        // sandboxed process can verify signed channel events. macOS already
        // allows these (allow-default, and the launch chain denies only
        // `identity.key`); Landlock grants nothing it is not told about, so
        // without this every peer key is unresolvable and verification
        // degrades silently — `verify_event` cannot tell "no key" from "no
        // signature". Public by construction, so this widens nothing.
        // `agents/` WHOLE, not two files per agent (#850 option (c) step 3).
        // Now that private keys live under `keys/`, the agents tree holds only
        // public material — profiles, `identity.pub`, `rotations.jsonl`, run
        // state — so granting it entire is the same posture macOS has always
        // had under `(allow default)`, and it has no after-seal gap: an agent
        // created later is inside the subtree, where an enumerated pair of
        // files per agent could never have named it.
        if let Some(mur_home) = agent_home.parent().and_then(|p| p.parent()) {
            let agents = mur_home.join("agents");
            if std::fs::metadata(&agents).is_ok() && !fs_read.contains(&agents) {
                fs_read.push(agents);
            }
            // #2318: verifiers resolve a pinned agent's key from its identity
            // pin, not its own files. Read-only: the dir is in `deny_paths`.
            let pins = mur_home.join(mur_common::identity_pin::IDENTITY_PINS_DIR);
            if std::fs::metadata(&pins).is_ok() && !fs_read.contains(&pins) {
                fs_read.push(pins);
            }
            // The human owner's public half (at-mention phase 2, A0), for the
            // same reason: verifying a human-signed event reads it. A
            // DIRECTORY grant, because `mur identity rekey` replaces
            // `identity.pub` by rename and Landlock pins a file grant to the
            // inode present at seal time. Existence-checked like every grant:
            // an `identity/` created after the seal is readable only after a
            // restart, which `mur identity init` says.
            let human = mur_common::identity::human::human_identity_dir(mur_home);
            if std::fs::metadata(&human).is_ok() && !fs_read.contains(&human) {
                fs_read.push(human);
            }
        }

        // Standard system write paths: `/dev/null` (see SYSTEM_WRITE_PATHS).
        for p in SYSTEM_WRITE_PATHS.iter().map(PathBuf::from) {
            if !fs_write.contains(&p) {
                fs_write.push(p);
            }
        }

        // Standard system read paths: libraries, certs, DNS config.
        let system_read = system_read_paths();
        for p in system_read {
            if !fs_read.contains(&p) {
                fs_read.push(p);
            }
        }

        let spawn_mode = ent.processes.spawn.mode;

        // Standard binary exec paths (needed for MCP spawn + shell tools).
        // Strict gets none (#2343): a whole-directory grant here re-opened
        // every system binary the SBPL `Strict` arm had just fenced, and on
        // Linux it is the only exec grant Landlock installs. Strict exec is
        // the literals and prefixes from `resolve_spawn_grants`, nothing else.
        let fs_exec = if spawn_mode == SpawnMode::Strict {
            Vec::new()
        } else {
            system_exec_paths(&home)
        };
        let (spawn_allowed_paths, spawn_allowed_prefixes) =
            super::spawn::resolve_spawn_grants(ent, &home, fleet_run_enabled, &mut dropped);

        let (net_allow_ports, net_allow_hosts, net_loopback_allowed) =
            match ent.network.outbound.mode {
                NetworkOutboundMode::Unrestricted => (None, None, false),
                NetworkOutboundMode::Restricted => {
                    // Issue #006: the built-in web set plus whatever extra
                    // ports the user explicitly declared. Deduped so a
                    // redundant re-declaration of 443 cannot emit two SBPL
                    // clauses / two Landlock rules. Only this arm reads
                    // `allow_ports`: Off and ProxyOnly below ignore it, so a
                    // stale entry in a profile whose mode was later tightened
                    // cannot reopen general TCP.
                    let mut ports = RESTRICTED_GENERAL_PORTS.to_vec();
                    for p in &ent.network.outbound.allow_ports {
                        if !ports.contains(p) {
                            ports.push(*p);
                        }
                    }
                    let hosts = Some(ent.network.outbound.allow_hosts.clone());
                    (Some(ports), hosts, true)
                }
                NetworkOutboundMode::ProxyOnly => {
                    // Deny general TCP (empty-but-present list), keep the host
                    // allowlist so the runtime's own client can resolve its
                    // loopback LLM endpoint. Loopback carve-outs are added by the
                    // port-assembly helpers; net_loopback_allowed = true is what
                    // lets them fire despite the empty general list.
                    (
                        Some(vec![]),
                        Some(ent.network.outbound.allow_hosts.clone()),
                        true,
                    )
                }
                NetworkOutboundMode::Off => (Some(vec![]), Some(vec![]), false),
            };

        // Issue #004, write side. Mirrors the read-side derivation above: a
        // worktree of a granted checkout is enumerated into the sealed policy
        // so the kernel and the tool gate agree.
        //
        // Derived from the USER-DECLARED write grants only, not from the
        // finished list. Everything appended between there and here is
        // runtime-owned (`agent_home`, `channels/`, `index/channels/`,
        // `open-items.jsonl`) and is not a git checkout, so scanning it would
        // be pure cost — but more importantly, deriving off a list this
        // function built itself is how a widening rule quietly compounds.
        //
        // Placed BEFORE `partition_write_grants` on purpose: a derived grant
        // gets exactly the same launch-chain treatment as a typed one. A
        // worktree that somehow overlapped the launch chain must be dropped
        // fail-closed like any other grant, never smuggled in by being added
        // after the check.
        let declared_writes: Vec<PathBuf> =
            ent.filesystem.write.iter().map(|s| expand(s)).collect();
        for granted in declared_writes {
            for wt in mur_common::worktree::worktrees_of(&granted) {
                // A derived grant gets the same deny treatment as a typed one
                // (#2160); otherwise a worktree would smuggle the denied path
                // back in after the check above.
                if !DENY_CARVES_GRANTS {
                    let self_home = launch_chain.agent_self_home();
                    let (_, dw) =
                        partition_against_denies(vec![wt.clone()], &user_denies, self_home);
                    if !dw.is_empty() {
                        record_deny_drops(&dw, "write", &mut dropped);
                        continue;
                    }
                }
                if !fs_write.contains(&wt) {
                    tracing::debug!(
                        worktree = %wt.display(),
                        main = %granted.display(),
                        "granting write to a git worktree of a granted checkout (#004)"
                    );
                    fs_write.push(wt);
                }
            }
        }

        // Linux Landlock cannot carve a protected path out of a grant (pure
        // allow-list), so any write grant overlapping the launch chain is
        // dropped whole here, fail-closed — and recorded for the runtime-doctor
        // (spec 2026-08-11). macOS carries the same field for symmetry; its
        // SBPL deny/re-allow carve-out needs no drop.
        let (_, dropped_grants) =
            crate::sandbox::linux::partition_write_grants(&fs_write, &launch_chain);
        // Only where the drop actually happens. Landlock cannot carve a grant,
        // so Linux drops it whole; macOS keeps the grant and re-closes the
        // overlap with `deny file-read*` clauses emitted after the allows
        // (last-match-wins), so the grant IS installed there. Recording these
        // on macOS would report a loss of access that did not occur.
        #[cfg(target_os = "linux")]
        for pth in &dropped_grants {
            dropped.push(mur_common::agent::DroppedGrant {
                path: pth.display().to_string(),
                verb: "write".into(),
                reason: "overlaps MUR's launch chain and cannot be carved (Landlock)".into(),
            });
        }
        // Export only what the kernel still grants: a later carve may have
        // pulled the path out of `fs_write`.
        let scratch_dir = scratch_dir.filter(|d| fs_write.contains(d));
        let pty = if DENY_CARVES_GRANTS {
            ent.processes.pty
        } else {
            super::deny_carve::effective_pty(ent.processes.pty, &user_denies, &mut dropped)
        };
        SandboxPolicy {
            dropped,
            fs_read,
            fs_write,
            scratch_dir,
            fs_deny,
            fs_no_delete,
            fs_exec,
            spawn_mode,
            spawn_allowed_paths,
            spawn_allowed_prefixes,
            net_allow_ports,
            net_allow_loopback_ports: Vec::new(),
            net_allow_loopback_v6_ports: Vec::new(),
            net_loopback_allowed,
            net_allow_hosts,
            memory_limit_mb: Some(ent.limits.memory_mb),
            launch_chain,
            dropped_grants,
            dropped_read_grants,
            fleet_conversations_grant: fleet_run_enabled,
            pty,
        }
    }
}
