use super::*;
use std::path::{Path, PathBuf};

#[test]
fn scratch_dir_is_mur_home_tmp_agent() {
    let got = agent_scratch_dir(Path::new("/m/agents/a")).unwrap();
    assert_eq!(got, PathBuf::from("/m/tmp/a"));
}

#[test]
fn root_has_no_mur_home() {
    assert!(matches!(
        agent_scratch_dir(Path::new("/")),
        Err(AgentPathError::NoMurHome(_))
    ));
}

#[test]
fn bare_relative_name_is_an_error() {
    assert!(agent_scratch_dir(Path::new("a")).is_err());
}

#[test]
fn scratch_env_sets_all_three_keys_to_the_dir() {
    let env = scratch_env(Path::new("/m/tmp/a"));
    let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["TMPDIR", "TMP", "TEMP"]);
    assert!(env.iter().all(|(_, v)| v == "/m/tmp/a"));
}

/// #1860: build tooling defaults its cache under `~/Library/Caches`, which the
/// sandbox denies. Point it at the agent's scratch dir instead, and give
/// sccache its own server socket there: a server already running on the
/// machine ignores a new `SCCACHE_DIR`, so without its own server the cache
/// dir is silently not used.
#[test]
fn cache_env_points_build_caches_into_the_scratch_dir() {
    let dir = Path::new("/m/tmp/a");
    // Built with `join`, not a literal: the separator is the platform's.
    let at = |leaf: &str| dir.join(leaf).display().to_string();
    let env = cache_env(dir, |_| false);
    assert_eq!(
        env,
        vec![
            ("SCCACHE_DIR".to_string(), at("sccache")),
            ("SCCACHE_SERVER_UDS".to_string(), at("sccache.sock")),
            ("ORT_CACHE_DIR".to_string(), at("ort-cache")),
        ]
    );
}

/// A value the caller or the user already chose is never overridden.
#[test]
fn cache_env_leaves_an_already_set_variable_alone() {
    let env = cache_env(Path::new("/m/tmp/a"), |k| k == "SCCACHE_DIR");
    let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["SCCACHE_SERVER_UDS", "ORT_CACHE_DIR"]);
    assert!(cache_env(Path::new("/m/tmp/a"), |_| true).is_empty());
}

/// A user who pinned their own sccache server (port or socket) keeps it: we
/// must not start a second, competing one.
#[test]
fn cache_env_respects_a_user_chosen_sccache_server() {
    for pinned in ["SCCACHE_SERVER_PORT", "SCCACHE_SERVER_UDS"] {
        let env = cache_env(Path::new("/m/tmp/a"), |k| k == pinned);
        assert!(
            env.iter().all(|(k, _)| k != "SCCACHE_SERVER_UDS"),
            "{pinned}: {env:?}"
        );
    }
}

/// A Unix socket path over the platform limit cannot be bound, so a deep
/// scratch dir skips the socket and keeps the two cache dirs.
#[test]
fn cache_env_skips_the_socket_when_the_path_is_too_long() {
    let long = format!("/m/tmp/{}", "a".repeat(120));
    let env = cache_env(Path::new(&long), |_| false);
    let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["SCCACHE_DIR", "ORT_CACHE_DIR"]);
}

#[cfg(unix)]
fn mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

#[cfg(unix)]
#[test]
fn fresh_scratch_dir_and_parent_are_0700() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("tmp").join("a");
    ensure_scratch_dir(&dir).unwrap();
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&home.path().join("tmp")), 0o700);
}

#[cfg(unix)]
#[test]
fn existing_0755_dirs_are_tightened_to_0700() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let parent = home.path().join("tmp");
    let dir = parent.join("a");
    std::fs::create_dir_all(&dir).unwrap();
    for p in [&parent, &dir] {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    ensure_scratch_dir(&dir).unwrap();
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&parent), 0o700);
}

/// Shared area dirs: created `0700`, and an existing `0755` one is tightened.
/// Only the dir itself — its parent (`<mur_home>`) is not ours to chmod.
#[cfg(unix)]
#[test]
fn private_dir_is_0700_and_leaves_the_parent_alone() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let fresh = home.path().join("shared");
    ensure_private_dir(&fresh).unwrap();
    assert_eq!(mode(&fresh), 0o700);
    assert_eq!(mode(home.path()), 0o755);

    let loose = fresh.join("pm");
    std::fs::create_dir(&loose).unwrap();
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();
    ensure_private_dir(&loose).unwrap();
    assert_eq!(mode(&loose), 0o700);
}

#[cfg(unix)]
#[test]
fn only_a_wrong_mode_needs_tightening() {
    assert!(!needs_tighten(0o040_700));
    assert!(needs_tighten(0o040_755));
    assert!(needs_tighten(0o040_500));
}

/// #1678: post-seal, `<mur_home>/tmp` is not writable, so a re-run on an
/// already-prepared dir must not `chmod` anything. `chmod` always bumps
/// ctime (even to the same mode), so an unchanged ctime proves no write.
#[cfg(unix)]
#[test]
fn already_prepared_dir_is_not_chmodded_again() {
    use std::os::unix::fs::MetadataExt;
    let home = tempfile::tempdir().unwrap();
    let parent = home.path().join("tmp");
    let dir = parent.join("a");
    ensure_scratch_dir(&dir).unwrap();
    let ctime = |p: &Path| {
        let m = std::fs::metadata(p).unwrap();
        (m.ctime(), m.ctime_nsec())
    };
    let before = (ctime(&parent), ctime(&dir));
    std::thread::sleep(std::time::Duration::from_millis(20));
    ensure_scratch_dir(&dir).unwrap();
    assert_eq!((ctime(&parent), ctime(&dir)), before);
}

mod prune {
    use super::super::prune::{PruneReport, prune_scratch};
    use std::fs;
    use std::time::{Duration, SystemTime};

    const DAY: Duration = Duration::from_secs(86_400);

    /// `now` sits 30 days ahead of the real clock, so anything touched
    /// during the test is "old"; pushing an mtime to `now` makes it fresh.
    fn future_now() -> SystemTime {
        SystemTime::now() + 30 * DAY
    }

    fn make_fresh(p: &std::path::Path, now: SystemTime) {
        fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(now)
            .unwrap();
    }

    /// #8: old file and old symlink go, fresh file stays, link target survives.
    #[cfg(unix)]
    #[test]
    fn removes_old_files_and_links_keeps_fresh_and_targets() {
        let d = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let now = future_now();
        let target = outside.path().join("keep.txt");
        fs::write(&target, "x").unwrap();
        fs::write(d.path().join("old.txt"), "o").unwrap();
        fs::write(d.path().join("fresh.txt"), "f").unwrap();
        make_fresh(&d.path().join("fresh.txt"), now);
        std::os::unix::fs::symlink(&target, d.path().join("link")).unwrap();

        let r = prune_scratch(d.path(), 7 * DAY, now);

        assert_eq!(
            r,
            PruneReport {
                removed: 2,
                kept: 1,
                errors: 0
            }
        );
        assert!(!d.path().join("old.txt").exists());
        assert!(d.path().join("fresh.txt").exists());
        assert!(fs::symlink_metadata(d.path().join("link")).is_err());
        assert!(target.exists(), "link target outside scratch must survive");
    }

    /// #8b: newest mtime anywhere in the tree decides; the root is kept.
    #[test]
    fn nested_tree_age_is_its_newest_entry() {
        let d = tempfile::tempdir().unwrap();
        let now = future_now();
        let live = d.path().join("target/debug/deps");
        fs::create_dir_all(&live).unwrap();
        fs::write(live.join("hot.o"), "h").unwrap();
        fs::write(d.path().join("target/cold.txt"), "c").unwrap();
        make_fresh(&live.join("hot.o"), now);
        let stale = d.path().join("stale/a/b");
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join("x"), "x").unwrap();

        let r = prune_scratch(d.path(), 7 * DAY, now);

        assert_eq!(
            r,
            PruneReport {
                removed: 1,
                kept: 1,
                errors: 0
            }
        );
        assert!(
            d.path().join("target/cold.txt").exists(),
            "no partial prune"
        );
        assert!(live.join("hot.o").exists());
        assert!(!d.path().join("stale").exists());
        assert!(d.path().exists());
    }

    /// One unreadable entry counts as an error and the pass continues.
    #[cfg(unix)]
    #[test]
    fn per_entry_error_is_counted_and_pass_continues() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let bad = d.path().join("bad");
        fs::create_dir_all(bad.join("inner")).unwrap();
        fs::write(d.path().join("old.txt"), "o").unwrap();
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o000)).unwrap();

        let r = prune_scratch(d.path(), 7 * DAY, future_now());

        fs::set_permissions(&bad, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(r.errors, 1);
        assert_eq!(r.removed, 1);
        assert!(bad.exists(), "an entry whose age is unknown is kept");
        assert!(!d.path().join("old.txt").exists());
    }

    #[test]
    fn missing_dir_is_one_error_not_a_panic() {
        let d = tempfile::tempdir().unwrap();
        let r = prune_scratch(&d.path().join("nope"), DAY, SystemTime::now());
        assert_eq!(
            r,
            PruneReport {
                removed: 0,
                kept: 0,
                errors: 1
            }
        );
    }
}

/// #2320: children name their agent so a run they record lands in its home.
#[test]
fn run_owner_env_names_the_agent() {
    let got = run_owner_env(Path::new("/m/agents/bob")).unwrap();
    assert_eq!(
        got,
        (
            mur_common::paths::RUN_OWNER_ENV.to_string(),
            "bob".to_string()
        )
    );
    assert!(run_owner_env(Path::new("/m/agents/..")).is_none());
}

/// Children share the runtime's per-agent CCR store, so a hash the hook
/// offloads is retrievable through the MCP tool and the `mur` CLI. It sits
/// outside the agent home, which every sibling may read.
#[test]
fn compress_store_env_points_at_the_agents_own_store() {
    let (k, v) = compress_store_env(Path::new("/m/agents/bob")).unwrap();
    assert_eq!(k, mur_compress::store_path::STORE_DIR_ENV);
    // Compare as components: on Windows the value mixes `/` and `\\`.
    assert_eq!(
        std::path::PathBuf::from(v).components().collect::<Vec<_>>(),
        Path::new("/m")
            .join("compress-agents")
            .join("bob")
            .components()
            .collect::<Vec<_>>()
    );
    assert!(compress_store_env(Path::new("/m/agents/..")).is_none());
}

/// mur-compress names the agents root itself (it sits below mur-common, so
/// the gateway can use it alone); the two must never disagree.
#[test]
fn compress_agents_dir_matches_mur_common() {
    assert_eq!(
        mur_compress::store_path::AGENTS_DIR,
        mur_common::paths::AGENTS
    );
}
