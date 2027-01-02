//! A pull must not replace what belongs to this device: the agent's identity
//! and the grants that name paths on this machine.
use super::*;
use std::fs;
use tempfile::tempdir;

fn profile(id: &str, pubkey: &str, key_version: u32, path: &str, persona: &str) -> String {
    format!(
        "id: {id}\nname: scout\npersona: {persona}\nentitlements:\n  filesystem:\n    read:\n    - {path}\n    write: []\nidentity:\n  pubkey: '{pubkey}'\n  algorithm: ed25519\n  key_version: {key_version}\n"
    )
}

fn pull(mur: &Path, id: &str, body: String) -> ApplyReport {
    let entity = FleetEntity {
        logical_id: id.into(),
        content_hash: "h".into(),
        version: 2,
        deleted: false,
        payload: Some(body),
    };
    apply_fleet_pull(mur, FleetEntityType::AgentProfile, &[entity]).unwrap()
}

fn seed(mur: &Path, body: &str) -> PathBuf {
    let dir = mur.join("agents/scout");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("profile.yaml");
    fs::write(&path, body).unwrap();
    path
}

#[test]
fn pull_keeps_this_devices_identity_and_grants() {
    let mur = tempdir().unwrap();
    let path = seed(mur.path(), &profile("a", "zLocal", 1, "/local/dir", "old"));

    pull(
        mur.path(),
        "a",
        profile("a", "", 0, "/Volumes/other/dir", "new"),
    );

    let got: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(got["persona"], "new", "shared settings still sync");
    assert_eq!(got["identity"]["pubkey"], "zLocal");
    assert_eq!(got["identity"]["key_version"], 1);
    assert_eq!(got["entitlements"]["filesystem"]["read"][0], "/local/dir");
}

fn entity(id: &str, version: i64, body: &str) -> FleetEntity {
    FleetEntity {
        logical_id: id.into(),
        content_hash: device_local::shared_hash(body).unwrap(),
        version,
        deleted: false,
        payload: Some(body.into()),
    }
}

#[test]
fn same_name_with_another_id_syncs_settings_and_settles() {
    let mur = tempdir().unwrap();
    let path = seed(
        mur.path(),
        &profile("mine", "zLocal", 1, "/local/dir", "old"),
    );
    let theirs = profile("theirs", "", 0, "/Volumes/other/dir", "new");
    let mut ents = vec![
        entity("mine", 1, &profile("mine", "", 0, "/x", "older")),
        entity("theirs", 2, &theirs),
    ];
    let mut manifest = FleetManifest::new();

    device_local::adopt_local_ids(mur.path(), &mut ents, &mut manifest);
    assert_eq!(ents.len(), 1, "only the newest one per agent");
    assert_eq!(ents[0].logical_id, "mine");
    apply_fleet_pull(mur.path(), FleetEntityType::AgentProfile, &ents).unwrap();
    conflict::record_pulled(&mut manifest, &ents, &[]);

    let got: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(got["id"], "mine");
    assert_eq!(got["persona"], "new");
    assert_eq!(got["identity"]["pubkey"], "zLocal");
    assert!(
        build_fleet_profile_changes(mur.path(), &manifest)
            .unwrap()
            .is_empty(),
        "a pull must not cause a push back"
    );
}

#[test]
fn new_agent_gets_its_own_key_and_no_foreign_paths() {
    let mur = tempdir().unwrap();
    pull(
        mur.path(),
        "a",
        profile("a", "zTheirs", 3, "/Volumes/other/dir", "new"),
    );
    let got: serde_yaml_ng::Value = serde_yaml_ng::from_str(
        &fs::read_to_string(mur.path().join("agents/scout/profile.yaml")).unwrap(),
    )
    .unwrap();
    let own = fs::read_to_string(mur.path().join("agents/scout/identity.pub")).unwrap();
    assert_eq!(got["identity"]["pubkey"], own.trim());
    assert_eq!(got["identity"]["key_version"], 0);
    let read = got["entitlements"]["filesystem"]["read"].as_sequence();
    assert!(read.unwrap().is_empty());
}

/// Others know the agent by that public key, so a sync must not replace it.
#[test]
fn a_pull_gives_no_new_key_to_an_agent_that_lost_its_private_one() {
    let mur = tempdir().unwrap();
    let path = seed(mur.path(), &profile("a", "zLocal", 1, "/x", "old"));
    let public = path.with_file_name("identity.pub");
    fs::write(&public, "zLocal").unwrap();

    let report = pull(mur.path(), "a", profile("a", "", 0, "/x", "new"));

    assert_eq!((report.written, report.keys_generated), (1, 0));
    assert_eq!(fs::read_to_string(public).unwrap(), "zLocal");
}

/// It may be the right key, so the way out is not to move it away.
#[cfg(unix)]
#[test]
fn an_unreadable_key_is_reported_as_one() {
    use std::os::unix::fs::PermissionsExt;
    let mur = tempdir().unwrap();
    let keys = mur.path().join("keys/scout");
    let file = keys.join("identity.key");
    fs::create_dir_all(&keys).unwrap();
    fs::write(&file, [7; 32]).unwrap();
    let chmod = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    for (path, usual) in [(&file, 0o600), (&keys, 0o700)] {
        chmod(path, 0o000);
        if fs::read(&file).is_ok() {
            chmod(path, usual);
            eprintln!("SKIP: running as root, which can read it anyway");
            return;
        }
        let report = pull(mur.path(), "a", profile("a", "", 0, "/x", "new"));
        chmod(path, usual);

        assert_eq!((report.written, report.keys_generated), (0, 0));
        let said = &report.skipped[0].reason;
        assert!(said.contains("Make it readable"), "{said}");
        assert!(!said.contains("away"), "{said}");
        assert!(!mur.path().join("agents/scout/profile.yaml").exists());
    }
    assert_eq!(fs::read(&file).unwrap(), [7; 32]);
}

#[test]
fn absolute_paths_are_recognised_from_every_os() {
    for path in ["/Volumes/x", r"C:\Users\x", "d:/x", r"\\server\share"] {
        assert!(device_local::is_absolute_on_any_os(path), "{path}");
    }
    for path in ["{{agent_home}}/out", "~/x", "cargo", "C:x", ""] {
        assert!(!device_local::is_absolute_on_any_os(path), "{path}");
    }
}

#[test]
fn pull_keeps_this_devices_transport_and_mcp_servers() {
    let mur = tempdir().unwrap();
    let with = |persona: &str, device: &str| {
        profile("a", "zLocal", 1, "/x", persona)
            + &format!(
                "transport:\n  socket:\n    bind: unix:///{device}/agent.sock\n\
                 mcp_servers:\n- name: tools\n  command: /{device}/bin/tools\n"
            )
    };
    let path = seed(mur.path(), &with("old", "here"));

    pull(mur.path(), "a", with("new", "there"));

    let got: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(got["persona"], "new");
    assert_eq!(
        got["transport"]["socket"]["bind"],
        "unix:///here/agent.sock"
    );
    assert_eq!(got["mcp_servers"][0]["command"], "/here/bin/tools");
}
