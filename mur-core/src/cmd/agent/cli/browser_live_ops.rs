//! The profile-backed [`LiveOps`] for `/browser live`: reads and writes the
//! agent's `profile.yaml`, re-pins the live entry, and backfills its grants.
//! Moved out of `browser_live_cmd.rs` verbatim.

use anyhow::Context;
use mur_common::agent::{FilesystemEntitlement, McpServerEntry, McpServerNetwork};

use super::browser_live_cmd::*;
use super::browser_live_effect::Effect;
use super::manage;
use crate::cmd::browser::bind_plan::ProfileHosts;

/// Whether `site`'s saved login state exists under `home`. Best-effort: if
/// the home cannot be resolved the answer is unknown (`None`), not "saved"
/// and not "missing" — a hint must neither fail the command nor send the user
/// to re-run `mur browser auth` for the wrong reason.
fn saved_in(home: anyhow::Result<std::path::PathBuf>, site: &str) -> Option<bool> {
    home.ok()
        .map(|home| mur_browser::paths::profile_state(&home, site).is_file())
}

/// Real profile-backed [`LiveOps`].
pub(crate) struct ProfileOps<'a>(pub &'a str);

impl LiveOps for ProfileOps<'_> {
    fn profile_saved(&mut self, site: &str) -> Option<bool> {
        saved_in(crate::cmd::agent::resolve_mur_home(), site)
    }
    fn profile_hosts(&mut self, site: &str) -> Option<ProfileHosts> {
        let home = crate::cmd::agent::resolve_mur_home().ok()?;
        crate::cmd::browser::bind::bound_domains(&home)(site)
    }
    fn record_research(&mut self, _agent: &str) -> anyhow::Result<()> {
        self.record_research_event()
    }
    fn record_profile_bound(
        &mut self,
        agent: &str,
        old: Option<&str>,
        new: &str,
    ) -> anyhow::Result<()> {
        let home = crate::cmd::agent::resolve_mur_home()?;
        crate::cmd::agent::mcp_network::record_profile_bound(
            &home,
            agent,
            LIVE_ENTRY,
            old,
            new,
            chrono::Utc::now(),
        )
    }
    fn servers(&mut self) -> anyhow::Result<Vec<McpServerEntry>> {
        Ok(crate::cmd::agent::load_profile_for_edit(self.0)?
            .1
            .mcp_servers)
    }
    fn mcp_add(&mut self, argv: &[String], network: McpServerNetwork) -> anyhow::Result<String> {
        let fs = self.prepared_fs()?;
        let command = LIVE_COMMAND.to_string();
        let browsers = mur_browser::chromium::system_browsers_dir();
        let spawn_dirs: Vec<String> = live_spawn_dir(browsers.as_deref()).into_iter().collect();
        let spawn = live_spawn();
        let policy = manage::Policy {
            fs: &fs,
            spawn: &spawn,
            spawn_dirs: &spawn_dirs,
        };
        Ok(
            manage::mcp_add_with_policy(
                self.0,
                LIVE_ENTRY,
                &command,
                argv,
                Some(network),
                &policy,
            )?
            .0,
        )
    }
    fn save(&mut self, servers: Vec<McpServerEntry>) -> anyhow::Result<(Vec<String>, Effect)> {
        Ok(self
            .locked_save(None, servers)?
            .expect("an unconditional save is never stale"))
    }
    fn save_if_unchanged(
        &mut self,
        expected: &[McpServerEntry],
        servers: Vec<McpServerEntry>,
    ) -> anyhow::Result<Option<(Vec<String>, Effect)>> {
        self.locked_save(Some(expected), servers)
    }
    fn pending_repairs(&mut self, servers: &[McpServerEntry]) -> anyhow::Result<Vec<String>> {
        // Same computation as `save`, on a copy that is never written. No
        // `prepared_fs` here: a preview must not create directories.
        let home = crate::cmd::agent::resolve_mur_home()?;
        let registry = mur_browser::chromium::system_server_registry_dir();
        let fs = live_fs(&home, registry.as_deref());
        let (_, mut profile) = crate::cmd::agent::load_profile_for_edit(self.0)?;
        Ok(apply_repairs(&mut profile, servers.to_vec(), &fs, std::env::current_exe())?.1)
    }
}

/// What the live server execs besides itself and the browser build dir: the
/// interpreter `mur browser record` launches the Playwright server with. The
/// install probe runs unsealed and cannot see this missing; the sealed agent
/// then fails the exec with EPERM and the browser tools never list (#2400).
fn live_spawn() -> Vec<String> {
    vec![crate::cmd::browser::perms::NODE.to_string()]
}

/// Re-pin the live entry onto this binary and backfill its fs/spawn grants on
/// `profile` in memory. Returns whether `servers` differ from the profile's,
/// and one note per repair. Shared by `save` and `pending_repairs` so the
/// preview names exactly what the write will do. `exe` is the running
/// binary (`current_exe()`), injected so a test can run this as the Hub.
fn apply_repairs(
    profile: &mut mur_common::AgentProfile,
    servers: Vec<McpServerEntry>,
    fs: &FilesystemEntitlement,
    exe: std::io::Result<std::path::PathBuf>,
) -> anyhow::Result<(bool, Vec<String>)> {
    let mut servers = servers;
    let mut notes = Vec::new();
    let mut spawn_command = None;
    if let Some(entry) = servers.iter_mut().find(|e| e.name == LIVE_ENTRY) {
        // Hash before any write: a binary we cannot hash must not be
        // pinned, and bailing here leaves the profile untouched.
        let command = LIVE_COMMAND.to_string();
        let resolved = live_pin_target(exe)
            .with_context(|| format!("resolve browser live command `{command}`"))?;
        let sha = crate::cmd::agent_mcp_pin::compute_binary_sha256(&resolved)?;
        notes.extend(repin_command(entry, &command, sha));
        spawn_command = Some(command);
    }
    let servers_changed = profile.mcp_servers != servers;
    profile.mcp_servers = servers;
    notes.extend(manage::merge_fs(&mut profile.entitlements.filesystem, fs));
    if let Some(command) = spawn_command {
        let browsers = mur_browser::chromium::system_browsers_dir();
        notes.extend(backfill_spawn(
            &mut profile.entitlements.processes.spawn,
            &command,
            live_spawn_dir(browsers.as_deref()).as_deref(),
        ));
    }
    Ok((servers_changed, notes))
}

/// Grant everything the live server execs: its own `command`, the
/// interpreter it launches (#2400), and the headless-shell build `dir`
/// (#1639). One note per new grant; a second call adds nothing.
///
/// `command` goes in verbatim: the runtime resolves a bare name through its
/// search dirs, so a re-pinned absolute `command` needs its own literal entry
/// or the seal denies the exec (EPERM) even though `mur` is allowlisted.
fn backfill_spawn(
    spawn: &mut mur_common::agent::SpawnEntitlement,
    command: &str,
    dir: Option<&str>,
) -> Vec<String> {
    let mut programs = vec![command.to_string()];
    programs.extend(live_spawn());
    let mut notes = manage::merge_spawn(&mut spawn.allowed, &programs);
    let dirs: Vec<String> = dir.into_iter().map(str::to_string).collect();
    notes.extend(manage::merge_spawn_dirs(&mut spawn.allowed_dirs, &dirs));
    notes
}

impl ProfileOps<'_> {
    /// Load, optionally compare, repair, and write `profile.yaml` while
    /// holding [`PROFILE_LOCK`]. `None` back means `expected` no longer
    /// matches what is on disk and nothing was written.
    fn locked_save(
        &self,
        expected: Option<&[McpServerEntry]>,
        servers: Vec<McpServerEntry>,
    ) -> anyhow::Result<Option<(Vec<String>, Effect)>> {
        let fs = self.prepared_fs()?;
        let home = crate::cmd::agent::resolve_mur_home()?;
        let _lock = lock_profile(&home.join("agents").join(self.0))?;
        let (path, mut profile) = crate::cmd::agent::load_profile_for_edit(self.0)?;
        if expected.is_some_and(|e| e != profile.mcp_servers.as_slice()) {
            return Ok(None);
        }
        let before = profile.clone();
        let (servers_changed, notes) =
            apply_repairs(&mut profile, servers, &fs, std::env::current_exe())?;
        // Nothing to persist: skip the write so `updated_at` stays put and the
        // caller can tell "no change" from "saved".
        if servers_changed || !notes.is_empty() {
            crate::cmd::agent::save_profile(&path, &mut profile)?;
        }
        // Classified like the running agent will: by the reload diff.
        Ok(Some((notes, Effect::of_write(&before, &profile))))
    }

    fn record_research_event(&self) -> anyhow::Result<()> {
        let home = crate::cmd::agent::resolve_mur_home()?;
        crate::cmd::agent::mcp_network::record_broad_audited_enabled(
            &home,
            self.0,
            LIVE_ENTRY,
            chrono::Utc::now(),
        )
    }

    /// [`live_fs`] for this install, vetted and ready to seal: same guards as
    /// `perm allow-*`, and write dirs created, since the seal drops a path
    /// that does not exist yet. Runs before any profile write.
    fn prepared_fs(&self) -> anyhow::Result<FilesystemEntitlement> {
        let home = crate::cmd::agent::resolve_mur_home()?;
        let registry = mur_browser::chromium::system_server_registry_dir();
        let fs = live_fs(&home, registry.as_deref());
        for (paths, write) in [(&fs.read, false), (&fs.write, true)] {
            for p in paths {
                crate::cmd::agent::perm::reject_ungrantable_path(self.0, p, write)?;
                if write {
                    std::fs::create_dir_all(p)
                        .with_context(|| format!("create browser live dir {p}"))?;
                }
            }
        }
        Ok(fs)
    }
}

/// Per-agent lock file serializing the browser writers' read-compare-write of
/// `profile.yaml`. Separate from `running.lock`, whose pid contents mean
/// "agent is running". Never removed.
const PROFILE_LOCK: &str = "profile.yaml.lock";

/// Exclusive `flock` on `<agent_dir>/profile.yaml.lock`, held until dropped.
/// Blocking: holders only span one load-and-write. `fs2` for the reasons in
/// `cli/login.rs::acquire_login_lock`.
fn lock_profile(agent_dir: &std::path::Path) -> anyhow::Result<std::fs::File> {
    use fs2::FileExt;
    let path = agent_dir.join(PROFILE_LOCK);
    let f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    f.lock_exclusive()
        .with_context(|| format!("lock {}", path.display()))?;
    Ok(f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_common::agent::SpawnEntitlement;

    fn profile() -> mur_common::AgentProfile {
        serde_yaml::from_str(include_str!(
            "../../../../../mur-common/tests/fixtures/minimal_profile.yaml"
        ))
        .unwrap()
    }

    /// The fixture's spawn policy with the given programs and no dirs.
    fn spawn(allowed: &[&str]) -> SpawnEntitlement {
        SpawnEntitlement {
            allowed: allowed.iter().map(|a| a.to_string()).collect(),
            allowed_dirs: Vec::new(),
            ..profile().entitlements.processes.spawn
        }
    }

    const MUR: &str = "/opt/mur/bin/mur";
    const SHELL: &str = "/browsers/chromium_headless_shell-1246";

    /// #2551, real filesystem: `profile_saved` resolves MUR's home from
    /// `MUR_HOME` and looks for `<home>/browser/profiles/<site>/state.json.age`.
    /// No `Fake`, so a wrong home or a wrong path fails here: the saved file
    /// is created at the documented location in a tempdir, and an identically
    /// named file under a decoy home or another site must not count.
    #[test]
    fn profile_saved_reads_the_real_state_file_under_mur_home() {
        let home = tempfile::tempdir().unwrap();
        let decoy = tempfile::tempdir().unwrap();
        let _env = mur_common::test_env::EnvGuard::set([(
            mur_common::home::MUR_HOME_ENV,
            home.path().as_os_str(),
        )]);
        let mut ops = ProfileOps("bob");

        // Absent: nothing on disk under the home.
        assert_eq!(ops.profile_saved("site"), Some(false), "no state file yet");

        // A state file under a different home, and one for a different site
        // under this home, must not make `site` look saved.
        let write = |root: &std::path::Path, site: &str| {
            let state = mur_browser::paths::profile_state(root, site);
            std::fs::create_dir_all(state.parent().unwrap()).unwrap();
            std::fs::write(&state, b"x").unwrap();
            state
        };
        write(decoy.path(), "site");
        write(home.path(), "other");
        assert_eq!(
            ops.profile_saved("site"),
            Some(false),
            "decoy home / other site"
        );

        // Present: the file at the real location under `MUR_HOME`.
        let state = write(home.path(), "site");
        assert_eq!(
            state,
            home.path().join("browser/profiles/site/state.json.age")
        );
        assert_eq!(ops.profile_saved("site"), Some(true), "state file exists");

        // A directory in place of the file is not a saved profile.
        std::fs::remove_file(&state).unwrap();
        std::fs::create_dir(&state).unwrap();
        assert_eq!(
            ops.profile_saved("site"),
            Some(false),
            "a directory is not a state file"
        );

        // Deleted again: back to unsaved.
        std::fs::remove_dir(&state).unwrap();
        assert_eq!(ops.profile_saved("site"), Some(false), "state file removed");
    }

    /// An unresolvable home is unknown, never "saved" or "missing"; a
    /// resolved one reports what is on disk.
    #[test]
    fn saved_in_is_unknown_when_the_home_does_not_resolve() {
        assert_eq!(saved_in(Err(anyhow::anyhow!("no home")), "site"), None);

        let home = tempfile::tempdir().unwrap();
        assert_eq!(saved_in(Ok(home.path().to_path_buf()), "site"), Some(false));
        let state = mur_browser::paths::profile_state(home.path(), "site");
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        std::fs::write(&state, b"x").unwrap();
        assert_eq!(saved_in(Ok(home.path().to_path_buf()), "site"), Some(true));
    }

    /// #2400: the sealed live server execs `node`; without the grant the exec
    /// fails with EPERM and the browser tools never list. The backfill adds
    /// it with the server's own command and build dir, exactly once.
    #[test]
    fn backfill_grants_the_interpreter_the_live_server_execs() {
        let node = crate::cmd::browser::perms::NODE.to_string();
        let mut spawn = spawn(&[]);

        let notes = backfill_spawn(&mut spawn, MUR, Some(SHELL));
        assert_eq!(spawn.allowed, vec![MUR.to_string(), node.clone()]);
        assert_eq!(spawn.allowed_dirs, vec![SHELL.to_string()]);
        assert!(
            notes.iter().any(|n| n == "allowed spawn of node"),
            "{notes:?}"
        );

        let again = backfill_spawn(&mut spawn, MUR, Some(SHELL));
        assert!(again.is_empty(), "{again:?}");
        assert_eq!(spawn.allowed.iter().filter(|a| **a == node).count(), 1);
    }

    /// A profile that already allows `node` (e.g. after `mur browser setup`)
    /// gets no duplicate and no note for it.
    #[test]
    fn backfill_keeps_an_existing_node_grant() {
        let node = crate::cmd::browser::perms::NODE.to_string();
        let mut spawn = spawn(&[&node]);
        let notes = backfill_spawn(&mut spawn, MUR, None);
        assert_eq!(spawn.allowed, vec![node, MUR.to_string()]);
        assert!(!notes.iter().any(|n| n.contains("node")), "{notes:?}");
        assert!(spawn.allowed_dirs.is_empty());
    }

    /// A bare `mur` entry does not cover a re-pinned absolute command: the
    /// literal path is added once, alongside the bare name.
    #[test]
    fn backfill_adds_the_absolute_command_beside_a_bare_name() {
        let mut spawn = spawn(&["mur"]);
        let notes = backfill_spawn(&mut spawn, MUR, None);
        assert_eq!(&spawn.allowed[..2], &["mur".to_string(), MUR.to_string()]);
        assert!(notes.iter().any(|n| n.contains(MUR)), "{notes:?}");
        assert!(backfill_spawn(&mut spawn, MUR, None).is_empty());
    }

    /// No live entry, no grant: saving other servers must not widen spawn.
    /// This path never hashes, so it stays cheap to run on the real profile.
    #[test]
    fn repairs_without_a_live_entry_grant_no_spawn() {
        let mut p = profile();
        let before = p.entitlements.processes.spawn.clone();
        let fs = FilesystemEntitlement::default();
        let (_, notes) = apply_repairs(&mut p, Vec::new(), &fs, std::env::current_exe()).unwrap();
        assert_eq!(p.entitlements.processes.spawn.allowed, before.allowed);
        assert_eq!(
            p.entitlements.processes.spawn.allowed_dirs,
            before.allowed_dirs
        );
        assert!(notes.is_empty(), "{notes:?}");
    }

    /// #2484: settled from the Hub, `current_exe()` is `mur-hub-gui`. The
    /// repair must pin the sibling `mur` (command and hash), never the Hub,
    /// and must also repair an entry a Hub settle already broke.
    #[test]
    fn repairs_from_the_hub_pin_the_sibling_mur_cli() {
        let dir = tempfile::tempdir().unwrap();
        let hub = dir.path().join("mur-hub-gui");
        let cli = dir.path().join("mur");
        std::fs::write(&hub, b"hub").unwrap();
        mur_common::test_fs::write_exe(&cli, b"cli");
        let cli_sha = crate::cmd::agent_mcp_pin::compute_binary_sha256(&cli).unwrap();
        let broken = McpServerEntry {
            name: LIVE_ENTRY.into(),
            command: hub.to_string_lossy().into_owned(),
            binary_sha256: Some(crate::cmd::agent_mcp_pin::compute_binary_sha256(&hub).unwrap()),
            ..Default::default()
        };
        let mut p = profile();
        let fs = FilesystemEntitlement::default();
        let (changed, _) = apply_repairs(&mut p, vec![broken], &fs, Ok(hub.clone())).unwrap();
        assert!(changed);
        let entry = p.mcp_servers.iter().find(|e| e.name == LIVE_ENTRY).unwrap();
        // #2673: bare name, so another install's runtime runs its own `mur`.
        assert_eq!(entry.command, "mur");
        assert_eq!(entry.binary_sha256.as_deref(), Some(cli_sha.as_str()));
        let hub_s = hub.to_string_lossy().into_owned();
        assert!(!p.entitlements.processes.spawn.allowed.contains(&hub_s));
    }
}
