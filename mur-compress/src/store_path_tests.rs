use super::*;

#[test]
fn shared_and_agent_paths() {
    let m = Path::new("/m");
    assert_eq!(shared_store_dir(m), PathBuf::from("/m/compress"));
    assert_eq!(
        agent_store_dir(m, "bob"),
        Some(PathBuf::from("/m/agents/bob/compress"))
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
        PathBuf::from("/m/agents/bob/compress")
    );
}

#[test]
fn agent_scoped_retrieve_looks_in_own_store_then_shared() {
    let m = Path::new("/m");
    let own = PathBuf::from("/m/agents/bob/compress");
    assert_eq!(
        retrieve_dirs_with(m, Some(own.clone())),
        vec![own, shared_store_dir(m)]
    );
}

/// The operator's CLI must find a hash from any agent's transcript.
#[test]
fn unscoped_retrieve_searches_shared_then_every_agent() {
    let tmp = tempfile::tempdir().unwrap();
    let m = tmp.path();
    for a in ["zed", "amy"] {
        std::fs::create_dir_all(m.join(AGENTS_DIR).join(a).join(STORE_DIR)).unwrap();
    }
    // An agent with no store, and a non-agent entry, are not searched.
    std::fs::create_dir_all(m.join(AGENTS_DIR).join("empty")).unwrap();
    std::fs::create_dir_all(m.join(AGENTS_DIR).join(".hidden").join(STORE_DIR)).unwrap();
    assert_eq!(
        retrieve_dirs_with(m, None),
        vec![
            shared_store_dir(m),
            m.join("agents/amy/compress"),
            m.join("agents/zed/compress"),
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
