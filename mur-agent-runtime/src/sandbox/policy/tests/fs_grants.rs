use super::*;

#[test]
fn agent_home_always_in_write() {
    let home = PathBuf::from("/tmp/agent_home");
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &home);
    assert!(policy.fs_write.contains(&home));
}

/// `cmd >/dev/null` and `ssh` both open `/dev/null` for writing; Landlock
/// denies that unless it is granted (found on a live Ubuntu 20.04 host).
#[test]
fn dev_null_always_in_write() {
    let home = PathBuf::from("/tmp/agent_home");
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &home);
    assert!(policy.fs_write.contains(&PathBuf::from("/dev/null")));
}

#[test]
fn own_profile_and_identity_key_always_denied() {
    // Issue #712: even a broad write grant covering the agents root (or
    // the agent's own dir) must not make the agent's profile.yaml /
    // identity.key writable — the self-escalation loop (self-edit +
    // self-restart) stays closed regardless of entitlements.
    let tmp = tempfile::tempdir().expect("tempdir");
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("mur");
    std::fs::create_dir_all(&agent_home).unwrap();
    let mut ent = minimal_entitlements();
    ent.filesystem.write = vec![
        mur_home.join("agents").to_string_lossy().into_owned(),
        agent_home.to_string_lossy().into_owned(),
    ];
    let policy = SandboxPolicy::from_entitlements(&ent, &agent_home);
    // Pinned by name, not only by iterating the constant: dropping the
    // public key material from the list would let the router agent sign
    // its own HITL approvals, and a loop over the list cannot notice that.
    for f in ["identity.pub", "rotations.jsonl", "ssh"] {
        assert!(
            SELF_PROTECTED_AGENT_FILES.contains(&f),
            "{f} must stay self-protected"
        );
    }
    for f in SELF_PROTECTED_AGENT_FILES {
        assert!(
            policy.fs_deny.contains(&agent_home.join(f)),
            "{f} must always be in fs_deny"
        );
    }
    // Only those files are denied — the rest of agent_home
    // (running.lock, running.sentinel, stderr.log) stays writable.
    assert!(policy.fs_write.contains(&agent_home));
}

/// The central-store entries the two tests below check, once granted and once
/// absent. `skills` is the shared skill store: `skills/get`, the loader and
/// the skill index all read it sealed (GHSA-j8mv-27gx-x7xj).
const CENTRAL_STORE_READS: [&str; 4] = ["config.yaml", "compress.yaml", "fleets", "skills"];

/// The runtime reads `config.yaml` unconditionally (model switch, skills,
/// remember, fleet_run). On Linux Landlock is deny-by-default, so without a
/// read grant `Config::load_or_default` silently returns DEFAULTS and the
/// agent runs on the wrong model with no error anywhere. Same for
/// `compress.yaml` (hook never engages) and `fleets/` (delegation cannot
/// resolve a fleet). Audit §7.1.
#[test]
fn the_runtimes_own_central_store_reads_are_granted() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("mur");
    std::fs::create_dir_all(&agent_home).unwrap();
    std::fs::write(mur_home.join("config.yaml"), "").unwrap();
    std::fs::write(mur_home.join("compress.yaml"), "").unwrap();
    std::fs::create_dir_all(mur_home.join("compress")).unwrap();
    std::fs::create_dir_all(mur_home.join("fleets")).unwrap();
    std::fs::create_dir_all(mur_home.join("skills")).unwrap();

    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);

    for name in CENTRAL_STORE_READS {
        assert!(
            policy.fs_read.contains(&mur_home.join(name)),
            "{name} must be readable or the runtime silently degrades: {:?}",
            policy.fs_read
        );
    }
}

/// Git-push, Landlock read side: an allowlisted agent gets exactly the registry
/// and its OWN status dir — not the broker dir, not broker-private state, not a
/// sibling's status. Off (the default), or enabled but this agent unlisted, it
/// gets nothing there.
#[test]
fn git_push_reads_are_exactly_registry_and_own_status_and_only_when_enabled() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("mur");
    std::fs::create_dir_all(&agent_home).unwrap();
    let reg = mur_common::git_push::registry_path(mur_home);
    let own = mur_common::git_push::status_dir(mur_home, "mur");
    let sibling = mur_common::git_push::status_dir(mur_home, "pm");
    let private = mur_common::git_push::private_dir(mur_home);
    for d in [&own, &sibling, &private] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(&reg, "repos: {}\n").unwrap();
    let broker = mur_common::git_push::broker_dir(mur_home);
    let reaches =
        |p: &SandboxPolicy, x: &std::path::Path| p.fs_read.iter().any(|r| x.starts_with(r));

    let off = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);
    assert!(
        !reaches(&off, &reg) && !reaches(&off, &own),
        "default off: {:?}",
        off.fs_read
    );

    std::fs::write(
        mur_home.join("config.yaml"),
        "git_push:\n  enabled: true\n  agents: [pm]\n",
    )
    .unwrap();
    let unlisted = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);
    assert!(
        !reaches(&unlisted, &reg) && !reaches(&unlisted, &own),
        "enabled but this agent unlisted: {:?}",
        unlisted.fs_read
    );

    std::fs::write(
        mur_home.join("config.yaml"),
        "git_push:\n  enabled: true\n  agents: [mur]\n",
    )
    .unwrap();
    let on = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);
    assert!(reaches(&on, &reg) && reaches(&on, &own), "{:?}", on.fs_read);
    assert!(!on.fs_read.contains(&broker), "never the whole broker dir");
    assert!(
        !reaches(&on, &private) && !reaches(&on, &sibling),
        "{:?}",
        on.fs_read
    );
}

/// ...and the grant is existence-checked like every other one (Issue 16):
/// a rule on a path that does not exist destabilizes the profile, so an
/// absent `compress.yaml` must not be emitted.
#[test]
fn absent_central_store_paths_are_not_granted() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("mur");
    std::fs::create_dir_all(&agent_home).unwrap();
    // Nothing created: no config.yaml, no compress.yaml, no fleets/, no skills/.

    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);

    for name in CENTRAL_STORE_READS {
        assert!(
            !policy.fs_read.contains(&mur_home.join(name)),
            "{name} does not exist and must not be granted"
        );
    }
}

/// The agents tree is granted WHOLE now, not two files per agent — so a
/// peer created after the seal is readable and signature verification does
/// not silently degrade (#850 option (c) step 3).
#[test]
fn the_agents_tree_is_readable_as_one_grant() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("mur");
    std::fs::create_dir_all(&agent_home).unwrap();
    std::fs::create_dir_all(mur_home.join("agents").join("pm")).unwrap();

    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);

    assert!(
        policy.fs_read.contains(&mur_home.join("agents")),
        "agents/ must be readable as one grant: {:?}",
        policy.fs_read
    );
    // ...and no private key is inside it to be exposed by that grant.
    assert!(
        !policy
            .fs_read
            .iter()
            .any(|p| p.starts_with(mur_home.join("keys"))),
        "keys/ must never appear in a read grant"
    );
}

/// The paths the builder itself adds must survive the read partition.
///
/// Partitioning the FINISHED `fs_read` instead of just the user-declared
/// part silently dropped `/private/tmp` whenever `mur_home` nested under
/// it — which is every temp-dir test, and would be a real agent under a
/// relocated MUR home. Only a human-declared grant may be dropped, because
/// only a human can fix it.
#[test]
fn the_builders_own_read_paths_survive_an_overbroad_user_grant() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("mur");
    std::fs::create_dir_all(&agent_home).unwrap();
    std::fs::create_dir_all(mur_home.join("secrets")).unwrap();
    std::fs::write(mur_home.join("config.yaml"), "").unwrap();

    let mut ent = minimal_entitlements();
    // Overbroad: contains <mur_home>/secrets, so it is dropped.
    ent.filesystem.read = vec![mur_home.to_string_lossy().into_owned()];
    let policy = SandboxPolicy::from_entitlements(&ent, &agent_home);

    assert!(policy.dropped_read_grants.contains(&mur_home.to_path_buf()));
    // ...but the builder's own additions are still there.
    assert!(
        policy.fs_read.contains(&mur_home.join("config.yaml")),
        "the runtime's own config read was collateral damage: {:?}",
        policy.fs_read
    );
    for sys in system_read_paths() {
        assert!(
            policy.fs_read.contains(&sys),
            "system read path {} was dropped: {:?}",
            sys.display(),
            policy.fs_read
        );
    }
}

/// A read grant that reaches the credential store is dropped whole and
/// RECORDED, so `mur agent doctor` can say so instead of the agent finding
/// out from an errno.
#[test]
fn an_overbroad_read_grant_is_recorded_as_dropped() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("mur");
    std::fs::create_dir_all(&agent_home).unwrap();
    std::fs::create_dir_all(mur_home.join("secrets")).unwrap();
    let skills = mur_home.join("skills");
    std::fs::create_dir_all(&skills).unwrap();

    let mut ent = minimal_entitlements();
    ent.filesystem.read = vec![
        mur_home.to_string_lossy().into_owned(),
        skills.to_string_lossy().into_owned(),
    ];
    let policy = SandboxPolicy::from_entitlements(&ent, &agent_home);

    assert!(
        policy.dropped_read_grants.contains(&mur_home.to_path_buf()),
        "{:?}",
        policy.dropped_read_grants
    );
    // Negative control: the narrow grant is not dropped.
    assert!(!policy.dropped_read_grants.contains(&skills));
}

#[test]
fn channels_dir_always_in_write() {
    // agent_home = <mur_home>/agents/<name> → channels = <mur_home>/channels,
    // granted even though minimal_entitlements lists no write paths.
    let home = PathBuf::from("/tmp/mur/agents/rs");
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &home);
    assert!(
        policy
            .fs_write
            .contains(&PathBuf::from("/tmp/mur/channels"))
    );
}

#[test]
fn open_items_log_is_writable_so_the_built_in_tool_works() {
    // The `open_item` tool has exactly one write target and no entitlement
    // of its own. Without this grant, "record a todo" failed for every
    // sandboxed agent while the tool's own docs said it needed nothing.
    let tmp = tempfile::tempdir().expect("tempdir");
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("mur");
    std::fs::create_dir_all(&agent_home).unwrap();
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);
    let log = mur_home.join(mur_open_items::LOG_FILE);
    assert!(policy.fs_write.contains(&log), "{:?}", policy.fs_write);
    // Created up front: a rule on a path that does not exist yet is
    // dropped at seal time, and the log is append-only from absent.
    assert!(log.exists());
}

#[test]
fn fleet_run_carveins_are_config_gated() {
    // Not allowlisted (no config.yaml) → no fleets/commander/conversations grants.
    let tmp = tempfile::tempdir().expect("tempdir");
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("mur");
    std::fs::create_dir_all(&agent_home).unwrap();
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);
    let dr_state = mur_common::paths::fleet_state_dir(mur_home, "deep-research");
    assert!(!policy.fs_write.contains(&dr_state));
    assert!(!policy.fs_write.contains(&mur_home.join("runs")));

    // Allowlisted in config.yaml → every run-state dir is carved in, and
    // `fleet-state/` only for the fleets the operator named.
    std::fs::write(
        mur_home.join("config.yaml"),
        "fleet_run:\n  agents: [mur]\n  fleets: [deep-research, ../escape]\n",
    )
    .unwrap();
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);
    for dir in mur_common::paths::RUN_STATE_DIRS {
        if dir == mur_common::paths::FLEET_STATE {
            continue;
        }
        assert!(
            policy.fs_write.contains(&mur_home.join(dir)),
            "{dir} should be carved in for an allowlisted agent"
        );
    }
    assert!(policy.fs_write.contains(&dr_state), "{:?}", policy.fs_write);
    // #2320: the shared `runs/` tree is never carved in — an agent's own runs
    // go to its home, and a whole-tree grant reaches every other agent's.
    assert!(
        !policy
            .fs_write
            .contains(&mur_home.join(mur_common::paths::RUNS))
    );
    // Not the whole tree: an agent must not queue work for a fleet it was
    // never allowed to run (a cron fleet would then run it unattended).
    assert!(
        !policy
            .fs_write
            .contains(&mur_home.join(mur_common::paths::FLEET_STATE))
    );
    // A traversal name in config.yaml never becomes a grant.
    assert!(
        policy
            .fs_write
            .iter()
            .all(|p| !p.to_string_lossy().contains("escape")),
        "{:?}",
        policy.fs_write
    );
    // The definitions are never writable from a run: members, limits,
    // HITL pre-approvals and the `.stopped` kill-switch all live there.
    assert!(
        policy
            .fs_write
            .iter()
            .all(|p| !p.starts_with(mur_home.join(mur_common::paths::FLEETS))),
        "{:?}",
        policy.fs_write
    );

    // Cross-router dispatch (#2116): the request inbox is writable and the
    // daemon heartbeat DIRECTORY readable, both created before the seal.
    let (inbox, heartbeat) = super::super::fleet_dispatch_dirs(mur_home);
    assert!(policy.fs_write.contains(&inbox), "{:?}", policy.fs_write);
    assert!(policy.fs_read.contains(&heartbeat), "{:?}", policy.fs_read);
    assert!(inbox.is_dir() && heartbeat.is_dir());

    // A different (non-allowlisted) agent stays denied.
    let other_home = mur_home.join("agents").join("dr_worker_1");
    std::fs::create_dir_all(&other_home).unwrap();
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &other_home);
    assert!(!policy.fs_write.contains(&dr_state));
    assert!(!policy.fs_write.contains(&inbox));
}

#[test]
fn tilde_expands_to_home_dir() {
    // Exercised via `deny` rather than `read`/`write`: deny entries are
    // exempt from the dead-grant existence filter by design (a stale
    // deny path is kept verbatim rather than dropped, since dropping it
    // would be fail-open). `~/Documents` may not exist on CI runners
    // (e.g. Ubuntu, no home Documents dir), so asserting through `read`
    // makes this test's outcome depend on runner environment. Routing
    // it through `deny` still exercises the same `expand` tilde
    // substitution logic while staying environment-independent.
    let mut ent = minimal_entitlements();
    ent.filesystem.deny.push("~/Documents".to_string());
    let agent_home = PathBuf::from("/tmp/agent_home_test");
    let policy = SandboxPolicy::from_entitlements(&ent, &agent_home);
    let expected = dirs::home_dir().unwrap().join("Documents");
    assert!(
        policy.fs_deny.contains(&expected),
        "~/Documents should expand to {expected:?}, got: {:?}",
        policy.fs_deny
    );
}

#[test]
fn deny_paths_propagated() {
    let agent_home = PathBuf::from("/tmp/agent_home_test");
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);
    let expected = dirs::home_dir().unwrap().join(".ssh");
    assert!(
        policy.fs_deny.contains(&expected),
        "~/.ssh should expand to {expected:?}, got: {:?}",
        policy.fs_deny
    );
}

#[test]
fn allow_extra_write_paths_adds_and_dedups() {
    let ent = minimal_entitlements();
    let agent_home = PathBuf::from("/tmp/a");
    let mut policy = SandboxPolicy::from_entitlements(&ent, &agent_home);
    let extra = PathBuf::from("/home/u/.mur/runtime/vlc-snapshots");
    policy.allow_extra_write_paths(std::slice::from_ref(&extra));
    assert!(policy.fs_write.contains(&extra));
    // Idempotent — re-adding doesn't duplicate.
    policy.allow_extra_write_paths(std::slice::from_ref(&extra));
    assert_eq!(policy.fs_write.iter().filter(|p| **p == extra).count(), 1);
}

/// The system prompt's output-locations rule (`output_locations_rule`)
/// tells every agent to put reports and scratch output in
/// `~/.mur/artifacts/<agent>/<run>/`. Nothing granted it, so an agent
/// following its own instructions was refused — observed 2026-09-13, after
/// which it reached for `/tmp` and tripped the tool-withdrawal path.
/// Two MUR-authored strings in direct contradiction, the same failure
/// shape `PATH_FORMS` exists to prevent.
#[test]
fn the_agents_own_artifacts_dir_is_granted_but_not_a_siblings() {
    let tmp = tempfile::tempdir().unwrap();
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("w1");
    std::fs::create_dir_all(&agent_home).unwrap();
    let ent = minimal_entitlements();
    let policy = SandboxPolicy::from_entitlements(&ent, &agent_home);

    let mine = mur_home.join("artifacts").join("w1");
    assert!(
        policy.fs_write.contains(&mine),
        "the agent must be able to write where the system prompt sends it: {:?}",
        policy.fs_write
    );
    // The grant idiom creates the dir so Landlock rules stick.
    assert!(mine.is_dir());

    // Negative controls: scoped to this agent, not the shared tree.
    assert!(
        !policy.fs_write.contains(&mur_home.join("artifacts")),
        "the whole artifacts tree must NOT be granted — every other \
             agent's output lives there"
    );
    assert!(
        !policy
            .fs_write
            .contains(&mur_home.join("artifacts").join("w2")),
        "a sibling agent's artifacts dir must never be writable"
    );
}

#[test]
fn channel_index_subdir_granted_not_whole_index_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("w1");
    std::fs::create_dir_all(&agent_home).unwrap();
    let ent = minimal_entitlements();
    let policy = SandboxPolicy::from_entitlements(&ent, &agent_home);
    assert!(
        policy.fs_write.contains(&mur_home.join("channels")),
        "pre-existing channels carve-out must remain"
    );
    assert!(
        policy
            .fs_write
            .contains(&mur_home.join("index").join("channels")),
        "channels read-model subdir must be granted alongside channels"
    );
    assert!(
        !policy.fs_write.contains(&mur_home.join("index")),
        "the whole index dir must NOT be granted — capabilities.json and \
             the lance stores also live there and must stay unwritable"
    );
    // The grant idiom creates the dir so Landlock rules stick.
    assert!(mur_home.join("index").join("channels").is_dir());
}

/// #1/#2: the per-agent scratch dir `<mur_home>/tmp/<agent>` is granted at
/// the kernel layer, created `0700`, never dropped, and never widened to
/// the shared `tmp/` root or a sibling.
#[test]
fn the_agents_own_scratch_dir_is_granted_but_not_a_siblings() {
    let tmp = tempfile::tempdir().unwrap();
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("w1");
    std::fs::create_dir_all(&agent_home).unwrap();
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);

    let mine = mur_home.join("tmp").join("w1");
    assert!(policy.fs_write.contains(&mine), "{:?}", policy.fs_write);
    assert!(mine.is_dir());
    assert!(!policy.fs_write.contains(&mur_home.join("tmp")));
    assert!(!policy.fs_write.contains(&mur_home.join("tmp").join("w2")));
    let mine_s = mine.to_string_lossy();
    assert!(
        policy.dropped.iter().all(|d| d.path != mine_s),
        "scratch grant must not be dropped: {:?}",
        policy.dropped
    );
}

/// #10 grant half: a home with no `<mur_home>/agents` ancestor grants no
/// scratch path and logs exactly the error the operator needs.
#[test]
fn scratch_grant_is_skipped_and_logged_when_helper_errs() {
    let (policy, log) = mur_test_log::capture(tracing::Level::ERROR, || {
        SandboxPolicy::from_entitlements(&minimal_entitlements(), Path::new("/w1"))
    });
    assert!(
        policy.fs_write.iter().all(|p| !p.ends_with("tmp/w1")),
        "{:?}",
        policy.fs_write
    );
    assert!(log.contains("scratch dir not granted"), "log: {log}");
}

#[test]
fn channel_heads_dir_is_never_writable_even_though_channels_is() {
    // The chain-head anchors in <mur_home>/channel-heads/ are the one thing
    // a sandboxed agent must not be able to move: it may append to the log
    // (channels/ grant above) but never advance or rewrite the trusted head.
    // No grant path may cover it — not channels/, not a parent, not itself.
    let tmp = tempfile::tempdir().unwrap();
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("w1");
    std::fs::create_dir_all(&agent_home).unwrap();
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);
    let heads = mur_home.join("channel-heads");
    assert!(
        policy.fs_write.contains(&mur_home.join("channels")),
        "precondition: the channels carve-out is still granted"
    );
    assert!(
        !policy.fs_write.iter().any(|p| heads.starts_with(p)),
        "channel-heads/ must not be covered by any write grant: {:?}",
        policy.fs_write
    );
    assert!(
        !policy.fs_write.contains(&heads),
        "channel-heads/ must not be granted directly"
    );
}

/// Pins the invariant `mur_core::channel_writer::KeySource` relies on:
/// "the signing key could be read from `keys/` ⟺ this process is outside
/// the sandbox ⟺ it may write `channel-heads/`". Both halves must hold in
/// the SAME policy, or a future change that makes `keys/` readable inside
/// the sandbox would let a sandboxed agent pick the `Disk` branch and move
/// the trusted head. `own_profile_and_identity_key_always_denied` and
/// `channel_heads_dir_is_never_writable…` each cover one half; this test
/// is the coupling.
#[test]
fn key_source_invariant_keys_unreadable_iff_channel_heads_unwritable() {
    let tmp = tempfile::tempdir().unwrap();
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("w1");
    std::fs::create_dir_all(mur_home.join("keys")).unwrap();
    std::fs::create_dir_all(&agent_home).unwrap();
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);
    let keys = mur_home.join("keys");
    let heads = mur_home.join("channel-heads");
    let reaches = |grants: &[PathBuf], x: &std::path::Path| grants.iter().any(|g| x.starts_with(g));
    let keys_readable = reaches(&policy.fs_read, &keys);
    let heads_writable = reaches(&policy.fs_write, &heads);
    assert!(
        !keys_readable,
        "keys/ readable inside the sandbox breaks KeySource::Disk ⇒ outside-sandbox: {:?}",
        policy.fs_read
    );
    assert!(
        !heads_writable,
        "channel-heads/ writable inside the sandbox lets a Disk-keyed writer move the head: {:?}",
        policy.fs_write
    );
    assert_eq!(
        keys_readable, heads_writable,
        "KeySource invariant: keys/ readability and channel-heads/ writability must agree"
    );
}

/// Spec 2026-10-25 P0-B, N1: under `write_protected_paths()` the fleet grants
/// all survive the partition, none reaches `commander/`, and the pinned
/// commander keys are granted for reading as FILES, only when present.
#[test]
fn fleet_grants_survive_the_partition_and_commander_is_read_only_per_file() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("mur");
    std::fs::create_dir_all(&agent_home).unwrap();
    std::fs::write(
        mur_home.join("config.yaml"),
        "fleet_run:\n  agents: [mur]\n  fleets: [deep-research]\n",
    )
    .unwrap();
    let commander = mur_home.join(mur_common::commander::COMMANDER_DIR);
    let pubs = [
        commander.join(mur_common::commander::COMMANDER_PUB),
        commander.join(mur_common::commander::COMMANDER_PREV_PUB),
    ];

    // No key pinned yet: nothing under commander/ is granted at all.
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);
    assert!(policy.fleet_conversations_grant);
    assert!(policy.fs_read.iter().all(|p| !p.starts_with(&commander)));
    assert!(policy.fs_write.iter().all(|p| !p.starts_with(&commander)));

    std::fs::create_dir_all(&commander).unwrap();
    for p in &pubs {
        std::fs::write(p, "z6Mk\n").unwrap();
    }
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);
    for p in &pubs {
        assert!(policy.fs_read.contains(p), "{} not readable", p.display());
    }
    assert!(!policy.fs_read.contains(&commander));
    assert!(policy.fs_write.iter().all(|p| !p.starts_with(&commander)));

    let fleet_dirs = super::super::fleet_run_write_dirs(mur_home);
    let (kept, dropped) =
        crate::sandbox::linux::partition_write_grants(&policy.fs_write, &policy.launch_chain);
    assert!(
        policy.dropped_grants.is_empty(),
        "{:?}",
        policy.dropped_grants
    );
    assert!(dropped.is_empty(), "{dropped:?}");
    for d in &fleet_dirs {
        assert!(kept.contains(d), "{} dropped", d.display());
        assert!(!d.starts_with(&commander));
    }

    // Not fleet-enabled → the flag stays false, so macOS keeps the deny.
    let other = mur_home.join("agents").join("other");
    std::fs::create_dir_all(&other).unwrap();
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &other);
    assert!(!policy.fleet_conversations_grant);
    assert!(policy.fs_read.iter().all(|p| !p.starts_with(&commander)));
}

/// #2316, as Landlock sees it: the grants that survive `partition_write_grants`
/// cover an allowlisted fleet's run directories, and NO granted path covers a
/// fleet the operator did not allowlist — so an agent of `deep-research`
/// cannot write `council`'s checkpoint, on either platform.
#[test]
fn fleet_run_dirs_are_writable_only_for_allowlisted_fleets() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("mur");
    std::fs::create_dir_all(&agent_home).unwrap();
    std::fs::write(
        mur_home.join("config.yaml"),
        "fleet_run:\n  agents: [mur]\n  fleets: [deep-research]\n",
    )
    .unwrap();
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);
    let (kept, _) =
        crate::sandbox::linux::partition_write_grants(&policy.fs_write, &policy.launch_chain);
    let covered = |p: &std::path::Path| kept.iter().any(|g| p.starts_with(g));

    let mine = mur_common::paths::fleet_run_dir(mur_home, "deep-research", "fleet-deep-research-1");
    let theirs = mur_common::paths::fleet_run_dir(mur_home, "council", "fleet-council-1");
    assert!(
        covered(&mine.join("checkpoint.json")),
        "own fleet's run not writable"
    );
    assert!(
        !covered(&theirs.join("checkpoint.json")),
        "another fleet's checkpoint is writable"
    );
    assert!(
        !kept.contains(&mur_home.join(mur_common::paths::FLEET_STATE)),
        "the fleet-state root is granted whole"
    );
}

/// #2379: an agent offered the built-in `parallel_jobs` can drop a request in
/// the jobs inbox and read the daemon heartbeat; one that is not, cannot.
#[test]
fn parallel_jobs_agents_get_the_jobs_inbox_and_heartbeat() {
    let tmp = tempfile::tempdir().unwrap();
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("pm");
    std::fs::create_dir_all(&agent_home).unwrap();
    let (inbox, heartbeat) = super::super::jobs_dispatch_dirs(mur_home);

    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);
    assert!(!policy.fs_write.contains(&inbox), "no targets, no grant");

    std::fs::write(
        mur_home.join("config.yaml"),
        "parallel_jobs:\n  targets: [coder]\n  requesters: [pm]\n",
    )
    .unwrap();
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);
    assert!(policy.fs_write.contains(&inbox), "{:?}", policy.fs_write);
    assert!(policy.fs_read.contains(&heartbeat), "{:?}", policy.fs_read);
    assert!(inbox.is_dir() && heartbeat.is_dir());
    // The daemon's run tree: readable for `mur_job_status`, never writable.
    let state = super::super::jobs_dispatch_state_dir(mur_home);
    assert!(policy.fs_read.contains(&state), "{:?}", policy.fs_read);
    assert!(
        !policy
            .fs_write
            .iter()
            .any(|w| w.starts_with(&state) || state.starts_with(w)),
        "{:?}",
        policy.fs_write
    );
    assert!(
        policy
            .launch_chain
            .protects_write(&state.join("run-1").join("request.yaml"))
            .is_some()
    );

    let other = mur_home.join("agents").join("qa");
    std::fs::create_dir_all(&other).unwrap();
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &other);
    assert!(
        !policy.fs_write.contains(&inbox),
        "not a requester, no grant"
    );
}

/// A0: the human's public half is a DIRECTORY read grant, so the file that
/// `mur identity rekey` replaces by rename stays readable after the seal
/// (Landlock pins a file grant to its inode).
#[test]
fn identity_dir_read_grant_is_the_directory() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("mur");
    std::fs::create_dir_all(&agent_home).unwrap();
    let dir = mur_common::identity::human::human_identity_dir(mur_home);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("identity.pub"), b"z").unwrap();
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);
    assert!(policy.fs_read.contains(&dir), "{:?}", policy.fs_read);
    assert!(!policy.fs_read.contains(&dir.join("identity.pub")));
    assert!(
        !policy
            .fs_write
            .iter()
            .any(|w| w.starts_with(&dir) || dir.starts_with(w))
    );
}

/// Existence-checked like every grant: no `identity/`, no rule.
#[test]
fn absent_identity_dir_gets_no_read_grant() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let agent_home = tmp.path().join("agents").join("mur");
    std::fs::create_dir_all(&agent_home).unwrap();
    let dir = mur_common::identity::human::human_identity_dir(tmp.path());
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);
    assert!(!policy.fs_read.contains(&dir));
}

/// Agent Shared Area: `<mur_home>/shared/` is readable by every agent, and
/// only `<mur_home>/shared/<self>/` is writable — created at startup, never
/// widened to the root or a peer's subtree.
#[test]
fn the_shared_area_is_readable_but_only_the_own_subtree_is_writable() {
    let tmp = tempfile::tempdir().unwrap();
    let mur_home = tmp.path();
    let agent_home = mur_home.join("agents").join("w1");
    std::fs::create_dir_all(&agent_home).unwrap();
    let policy = SandboxPolicy::from_entitlements(&minimal_entitlements(), &agent_home);

    let root = mur_common::paths::shared_dir(mur_home);
    let mine = mur_common::paths::agent_shared_dir(mur_home, "w1");
    assert!(policy.fs_read.contains(&root), "{:?}", policy.fs_read);
    assert!(policy.fs_write.contains(&mine), "{:?}", policy.fs_write);
    assert!(mine.is_dir(), "runtime creates shared/<self>/ at startup");
    #[cfg(unix)]
    for d in [&root, &mine] {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(d).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "{}", d.display());
    }
    assert!(!policy.fs_write.contains(&root));
    assert!(
        !policy
            .fs_write
            .contains(&mur_common::paths::agent_shared_dir(mur_home, "w2"))
    );
}
