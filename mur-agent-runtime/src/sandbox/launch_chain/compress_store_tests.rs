//! CCR store isolation: an agent reaches its own `compress-agents/<name>` and
//! nothing else — not a sibling's store, not the shared `compress/`.

use super::*;

fn chain(mur: &Path, name: &str) -> LaunchChain {
    LaunchChain::for_test(&mur.join("agents").join(name), &mur.join("bin"), mur)
}

#[test]
fn the_tool_gate_refuses_every_store_but_the_agents_own() {
    let mur = PathBuf::from("/m");
    let c = chain(&mur, "alice");
    for p in [
        mur.join("compress"),
        mur.join("compress").join("store").join("abc"),
        mur.join("compress-agents"),
        mur.join("compress-agents").join("bob"),
        mur.join("compress-agents").join("bob").join("store"),
        // A name that only shares a prefix is still a sibling.
        mur.join("compress-agents").join("alice2"),
    ] {
        assert!(c.protects_read(&p).is_some(), "read {}", p.display());
        assert!(c.protects_write(&p).is_some(), "write {}", p.display());
    }
    let own = mur.join("compress-agents").join("alice");
    for p in [own.clone(), own.join("store").join("abc")] {
        assert!(c.protects_read(&p).is_none(), "read {}", p.display());
        assert!(c.protects_write(&p).is_none(), "write {}", p.display());
    }
}

/// Landlock has no deny rule, so a broad grant covering the stores is dropped
/// whole — the same fail-closed treatment as the credential store — while a
/// grant of exactly the own store survives.
#[test]
fn landlock_partitions_drop_grants_reaching_a_foreign_store() {
    let tmp = tempfile::tempdir().unwrap();
    let mur = tmp.path().to_path_buf();
    let c = chain(&mur, "alice");
    let own = mur.join("compress-agents").join("alice");
    let bob = mur.join("compress-agents").join("bob");
    let shared = mur.join("compress");
    for d in [&own, &bob, &shared] {
        std::fs::create_dir_all(d).unwrap();
    }
    for partition in [
        LaunchChain::partition_read_grants,
        LaunchChain::partition_grants,
    ] {
        let (kept, dropped) = partition(
            &c,
            &[
                own.clone(),
                bob.clone(),
                shared.clone(),
                mur.join("compress-agents"),
            ],
        );
        assert_eq!(kept, vec![own.clone()]);
        assert_eq!(dropped.len(), 3, "{dropped:?}");
    }
}

/// The SBPL side: both roots denied for read and write, the own store carved
/// out, emitted with the credential denies after every allow.
#[cfg(target_os = "macos")]
#[test]
fn sbpl_denies_foreign_stores_and_carves_out_the_own_one() {
    let mur = PathBuf::from("/m");
    let policy = crate::sandbox::SandboxPolicy {
        fs_write: vec![mur.join("compress-agents").join("alice")],
        launch_chain: chain(&mur, "alice"),
        ..Default::default()
    };
    let sbpl = crate::sandbox::macos::build_sbpl_profile(&policy);
    let own = "(require-not (subpath \"/m/compress-agents/alice\"))";
    for root in ["/m/compress", "/m/compress-agents"] {
        for op in ["file-read*", "file-write*"] {
            let want = format!("(deny {op} (require-all (subpath \"{root}\") {own}))");
            assert!(sbpl.contains(&want), "missing {want}\n{sbpl}");
        }
    }
    let grant = sbpl
        .find("(allow file-write* (subpath \"/m/compress-agents/alice\"))")
        .expect("own store grant");
    let deny = sbpl.find("(deny file-read* (require-all").unwrap();
    assert!(grant < deny, "deny must follow the grant (last-match-wins)");
}
