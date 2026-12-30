use super::*;

/// The media tools read the user's local model from the registry, and Landlock
/// has no allow-default for reads.
#[test]
fn only_an_agent_with_vlc_may_read_the_model_registry() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let agent_home = tmp.path().join("agents").join("mur");
    std::fs::create_dir_all(&agent_home).unwrap();
    let registry = tmp.path().join("models.yaml");
    std::fs::write(&registry, "schema_version: 1\n").unwrap();
    for vlc in [false, true] {
        let mut ent = minimal_entitlements();
        ent.processes.vlc = vlc;
        let policy = SandboxPolicy::from_entitlements(&ent, &agent_home);
        assert_eq!(policy.fs_read.contains(&registry), vlc);
        assert!(!policy.fs_write.contains(&registry));
    }
}
