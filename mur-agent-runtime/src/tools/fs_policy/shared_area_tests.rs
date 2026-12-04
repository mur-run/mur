//! Agent Shared Area §2/§7: every agent reads all of `<mur_home>/shared/`
//! and writes only `<mur_home>/shared/<self>/`.

use super::*;

const TEST_AGENT: &str = "test-agent";

/// A canonical `<mur_home>` with agent homes for `names`.
fn mur_home(names: &[&str]) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    for n in names {
        std::fs::create_dir_all(root.join("agents").join(n)).unwrap();
    }
    (tmp, root)
}

fn shared(root: &Path) -> PathBuf {
    mur_common::paths::shared_dir(root)
}

fn read_ok(fs: &FilesystemEntitlement, p: &Path) -> bool {
    let chain = crate::sandbox::launch_chain::LaunchChain::inert();
    check_read_entitlement(fs, p, &chain).is_ok()
}

fn write_ok(fs: &FilesystemEntitlement, p: &Path) -> bool {
    let chain = crate::sandbox::launch_chain::LaunchChain::inert();
    check_write_entitlement(TEST_AGENT, fs, p, &chain).is_ok()
}

#[test]
fn an_agent_reads_a_peers_shared_dir_but_cannot_write_it() {
    let (_t, root) = mur_home(&["me", "peer"]);
    let peer_run = shared(&root).join("peer/run1");
    std::fs::create_dir_all(&peer_run).unwrap();
    std::fs::write(peer_run.join("out.md"), "x").unwrap();
    let fs = for_file_tools(FilesystemEntitlement::default(), &root.join("agents/me"));

    assert!(read_ok(&fs, &peer_run.join("out.md")), "peer's shared file");
    assert!(
        !write_ok(&fs, &peer_run.join("new.md")),
        "peer's shared subtree must not be writable"
    );
    assert!(
        !write_ok(&fs, &shared(&root).join("loose.md")),
        "the shared root itself is not writable"
    );
}

#[test]
fn an_agent_writes_and_reads_its_own_shared_subtree() {
    let (_t, root) = mur_home(&["me"]);
    let mine = shared(&root).join("me/run1");
    std::fs::create_dir_all(&mine).unwrap();
    let fs = for_file_tools(FilesystemEntitlement::default(), &root.join("agents/me"));

    assert!(write_ok(&fs, &mine.join("out.md")));
    assert!(read_ok(&fs, &mine));
}

#[test]
fn the_shared_dir_name_comes_from_the_common_constant() {
    let (_t, root) = mur_home(&["me"]);
    let fs = for_file_tools(FilesystemEntitlement::default(), &root.join("agents/me"));
    let want = mur_common::paths::shared_dir(&root)
        .to_string_lossy()
        .into_owned();
    assert!(fs.read.contains(&want), "{:?}", fs.read);
}

#[test]
fn private_dirs_stay_private() {
    let (_t, root) = mur_home(&["me", "peer"]);
    let fs = for_file_tools(FilesystemEntitlement::default(), &root.join("agents/me"));
    for private in ["artifacts/peer/r.md", "tmp/peer/x"] {
        let p = root.join(private);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "x").unwrap();
        assert!(!read_ok(&fs, &p), "{private} must stay unreadable");
    }
}

/// `shared/peer/x -> artifacts/peer/` must not publish the artifacts, and
/// `shared/me/x -> <elsewhere>` must not launder a write.
#[cfg(unix)]
#[test]
fn symlink_escape_out_of_shared_is_denied() {
    let (_t, root) = mur_home(&["me", "peer"]);
    let secret_dir = root.join("artifacts/peer");
    std::fs::create_dir_all(&secret_dir).unwrap();
    std::fs::write(secret_dir.join("report.md"), "s").unwrap();
    let peer_shared = shared(&root).join("peer");
    std::fs::create_dir_all(&peer_shared).unwrap();
    std::os::unix::fs::symlink(&secret_dir, peer_shared.join("link")).unwrap();

    let fs = for_file_tools(FilesystemEntitlement::default(), &root.join("agents/me"));
    // What `read_file` does: canonicalize, then check.
    let canonical = std::fs::canonicalize(peer_shared.join("link/report.md")).unwrap();
    assert!(canonical.starts_with(&secret_dir));
    assert!(
        !read_ok(&fs, &canonical),
        "escape via symlink must be denied"
    );

    // Same on the write side: a link in my own subtree to a peer's.
    let my_shared = shared(&root).join("me");
    std::fs::create_dir_all(&my_shared).unwrap();
    let peer_target = root.join("agents/peer");
    std::os::unix::fs::symlink(&peer_target, my_shared.join("hop")).unwrap();
    let canonical = std::fs::canonicalize(my_shared.join("hop")).unwrap();
    assert!(!write_ok(&fs, &canonical), "write must follow the link");
}

/// An agent whose home carries no valid agent name has no `<self>` subtree:
/// it reads the shared area and writes none of it.
#[test]
fn an_agent_without_an_identity_is_read_only() {
    let (_t, root) = mur_home(&["bad name"]);
    let peer_file = shared(&root).join("peer/run1/out.md");
    std::fs::create_dir_all(peer_file.parent().unwrap()).unwrap();
    std::fs::write(&peer_file, "x").unwrap();
    let home = root.join("agents/bad name");
    let fs = for_file_tools(FilesystemEntitlement::default(), &home);

    assert!(read_ok(&fs, &peer_file));
    assert!(!write_ok(&fs, &shared(&root).join("bad name/run1/o.md")));
    assert!(!write_ok(&fs, &shared(&root).join("peer/run1/o.md")));
}

#[test]
fn the_shared_grant_is_not_duplicated_on_a_second_pass() {
    let (_t, root) = mur_home(&["me"]);
    let home = root.join("agents/me");
    let once = for_file_tools(FilesystemEntitlement::default(), &home);
    let twice = for_file_tools(once.clone(), &home);
    assert_eq!((&once.read, &once.write), (&twice.read, &twice.write));
}
