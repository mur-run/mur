use super::*;

#[test]
fn shared_and_agent_paths() {
    let m = Path::new("/m");
    assert_eq!(shared_store_dir(m), PathBuf::from("/m/compress"));
    assert_eq!(
        agent_store_dir(m, "bob"),
        Some(PathBuf::from("/m/compress-agents/bob"))
    );
}

/// The header value becomes a path segment: anything that is not an agent
/// name falls back to the shared store instead of being joined.
#[test]
fn invalid_agent_names_never_become_paths() {
    let m = Path::new("/m");
    for bad in ["", "..", "../x", "a/b", "-x", "a b", &"a".repeat(65)] {
        assert_eq!(agent_store_dir(m, bad), None, "{bad:?}");
        assert_eq!(store_dir_for_agent(m, Some(bad)), shared_store_dir(m));
    }
    assert_eq!(store_dir_for_agent(m, None), shared_store_dir(m));
    assert_eq!(
        store_dir_for_agent(m, Some(" bob ")),
        PathBuf::from("/m/compress-agents/bob")
    );
}

/// The store sits outside the agent's home, keyed by its name.
#[test]
fn store_for_an_agent_home() {
    assert_eq!(
        store_dir_for_home(Path::new("/m/agents/bob")),
        Some(PathBuf::from("/m/compress-agents/bob"))
    );
    assert_eq!(store_dir_for_home(Path::new("/m/agents/..")), None);
    assert_eq!(store_dir_for_home(Path::new("bob")), None);
    assert_eq!(store_dir_for_home(Path::new("/m/elsewhere/bob")), None);
}

#[test]
fn agent_scoped_retrieve_looks_in_its_own_store_only() {
    let m = Path::new("/m");
    let own = PathBuf::from("/m/compress-agents/bob");
    assert_eq!(retrieve_dirs_with(m, Some(own.clone())), vec![own]);
}

/// The operator's CLI must find a hash from any agent's transcript.
#[test]
fn unscoped_retrieve_searches_shared_then_every_agent() {
    let tmp = tempfile::tempdir().unwrap();
    let m = tmp.path();
    for a in ["zed", "amy"] {
        std::fs::create_dir_all(m.join(AGENT_STORES_DIR).join(a)).unwrap();
    }
    // A non-agent entry and a stray file are not searched.
    std::fs::create_dir_all(m.join(AGENT_STORES_DIR).join(".hidden")).unwrap();
    std::fs::write(m.join(AGENT_STORES_DIR).join("file"), "").unwrap();
    assert_eq!(
        retrieve_dirs_with(m, None),
        vec![
            shared_store_dir(m),
            m.join("compress-agents/amy"),
            m.join("compress-agents/zed"),
        ]
    );
}

#[test]
fn retrieve_from_finds_the_entry_in_a_later_store() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    let cfg = CompressConfig::default();
    std::fs::create_dir_all(&a).unwrap();
    let eng = crate::CompressEngine::new(&b, cfg.clone()).unwrap();
    let r = eng.compress(&"plain prose line\n".repeat(200), None);
    let hash = r.hash.expect("offloaded");

    let missing = tmp.path().join("missing");
    let dirs = vec![missing.clone(), a.clone(), b];
    assert!(matches!(
        retrieve_from(&dirs, &cfg, &hash, None),
        RetrieveResult::Full { .. }
    ));
    assert!(matches!(
        retrieve_from(&[a], &cfg, &hash, None),
        RetrieveResult::NotFound
    ));
    assert!(!missing.exists(), "a retrieve must not create a store");
}

#[test]
fn is_agent_store_matches_only_agent_store_dirs() {
    let home = Path::new("/m");
    assert!(is_agent_store(&agent_store_dir(home, "bob").unwrap()));
    assert!(!is_agent_store(&shared_store_dir(home)));
    assert!(!is_agent_store(&agent_stores_root(home)));
    assert!(!is_agent_store(&home.join("other").join("bob")));
}

/// #2951: only an explicit "no route" stops the gateway offloading; a caller
/// that predates the header (absent) or sends junk keeps today's behaviour.
#[test]
fn only_an_explicit_no_refuses_offload() {
    assert!(!may_offload(Some(RETRIEVABLE_NO)));
    assert!(!may_offload(Some(" 0 ")));
    assert!(may_offload(Some(RETRIEVABLE_YES)));
    assert!(may_offload(None));
    assert!(may_offload(Some("maybe")));
}
