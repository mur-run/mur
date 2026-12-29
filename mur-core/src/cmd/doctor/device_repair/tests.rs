use super::*;
use std::fs;
use tempfile::TempDir;

const ID: &str = "own-id";
const KEY: &str = "zOwn";

fn seed(edit: impl FnOnce(&mut AgentProfile)) -> (TempDir, std::path::PathBuf) {
    let mur = tempfile::tempdir().unwrap();
    let home = mur.path().join("agents/scout");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join(identity_pin::PUBKEY_FILE), KEY).unwrap();
    let rotation = serde_json::json!({
        "schema": 1, "uuid": ID, "algorithm": "ed25519", "old_pubkey": "",
        "new_pubkey": KEY, "old_key_version": 0, "new_key_version": 1,
        "rotated_at": "2026-01-01T00:00:00Z", "reason": "emergency",
    });
    fs::write(home.join(identity_pin::CHAIN_FILE), format!("{rotation}\n")).unwrap();
    let mut profile = AgentProfile::default_for_tests();
    profile.name = "scout".into();
    profile.id = ID.into();
    profile.identity.pubkey = KEY.into();
    profile.identity.key_version = 1;
    profile.entitlements.filesystem.read = vec![mur.path().display().to_string()];
    profile.entitlements.filesystem.write = vec!["{{agent_home}}/out".into()];
    entitlements_pin::write_pin(mur.path(), "scout", &profile.entitlements).unwrap();
    edit(&mut profile);
    let path = home.join("profile.yaml");
    fs::write(&path, serde_yaml_ng::to_string(&profile).unwrap()).unwrap();
    (mur, path)
}

fn load(path: &Path) -> AgentProfile {
    serde_yaml_ng::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn restores_what_another_devices_profile_replaced() {
    let (mur, path) = seed(|p| {
        p.id = "their-id".into();
        p.identity = IdentityConfig::default();
        p.entitlements.filesystem.read = vec!["/no/such/mur-test-dir".into()];
    });
    let before = fs::read_to_string(&path).unwrap();
    assert!(check(mur.path(), "scout", &load(&path)).is_some());

    fix(mur.path(), "scout").unwrap();

    let got = load(&path);
    assert_eq!(got.id, ID);
    assert_eq!(got.identity.pubkey, KEY);
    assert_eq!(got.identity.key_version, 1);
    assert_eq!(
        got.entitlements.filesystem.read,
        [mur.path().display().to_string()]
    );
    assert!(check(mur.path(), "scout", &got).is_none());
    let backup = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().contains(".bak-"))
        .unwrap();
    assert_eq!(fs::read_to_string(backup).unwrap(), before);
}

#[test]
fn removes_dead_grants_and_moves_the_pin_with_them() {
    let (mur, path) = seed(|_| {});
    let mut profile = load(&path);
    profile
        .entitlements
        .filesystem
        .read
        .push("/no/such/mur-test-dir".into());
    fs::write(&path, serde_yaml_ng::to_string(&profile).unwrap()).unwrap();
    entitlements_pin::write_pin(mur.path(), "scout", &profile.entitlements).unwrap();

    fix(mur.path(), "scout").unwrap();

    let got = load(&path);
    assert_eq!(got.entitlements.filesystem.read.len(), 1);
    assert_eq!(
        got.entitlements.filesystem.write,
        ["{{agent_home}}/out"],
        "a template is not a dead path"
    );
    assert_eq!(
        entitlements_pin::check(mur.path(), "scout", &got.entitlements).unwrap(),
        entitlements_pin::PinCheck::Match
    );
}

#[test]
fn leaves_a_healthy_profile_alone() {
    let (mur, path) = seed(|_| {});
    let before = fs::read_to_string(&path).unwrap();
    assert_eq!(fix(mur.path(), "scout").unwrap(), ["nothing to fix"]);
    assert_eq!(fs::read_to_string(path).unwrap(), before);
}

#[test]
fn refuses_a_key_its_rotation_record_does_not_lead_to() {
    let (mur, path) = seed(|_| {});
    let before = fs::read_to_string(&path).unwrap();
    fs::write(path.with_file_name(identity_pin::PUBKEY_FILE), "zOther").unwrap();
    assert!(fix(mur.path(), "scout").is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), before);
}
