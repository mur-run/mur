use super::*;

/// The runtime's own profile fixture, with the webhook switched on or off.
fn profile_with(webhook: Option<&str>) -> Profile {
    let dir = tempfile::tempdir().unwrap();
    let agent_home = dir.path().join("agents").join("agent_t");
    std::fs::create_dir_all(&agent_home).unwrap();
    let mut yaml: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(include_str!("../../tests/fixtures/profile_stdio.yaml")).unwrap();
    if let Some(secret_ref) = webhook {
        yaml["transport"]["webhook"] = serde_yaml_ng::from_str(&format!(
            "{{ enabled: true, bind: \"127.0.0.1\", port: 0, hmac_secret_ref: \"{secret_ref}\" }}"
        ))
        .unwrap();
    }
    std::fs::write(
        agent_home.join("profile.yaml"),
        serde_yaml_ng::to_string(&yaml).unwrap(),
    )
    .unwrap();
    std::fs::write(agent_home.join("sys_prompt.md"), "You are a test.").unwrap();
    Profile::load(&agent_home).unwrap()
}

const TIMEOUT: Duration = Duration::from_secs(10);

/// No real keychain in these tests: a lookup reads as absent.
fn no_keychain() -> mur_common::test_env::EnvGuard {
    let mut g =
        mur_common::test_env::EnvGuard::set([(mur_common::secret::ENV_KEYCHAIN_DISABLED, "1")]);
    g.unset_var(mur_common::secret::ENV_KEYCHAIN_ALLOW);
    g
}

#[test]
fn nothing_is_read_when_the_webhook_is_off() {
    let p = profile_with(None);
    assert!(resolve_before_seal(&p, TIMEOUT).unwrap().is_none());
}

#[test]
fn a_ref_without_a_colon_keeps_its_format_error() {
    let p = profile_with(Some("no-colon"));
    let err = resolve_before_seal(&p, TIMEOUT).unwrap_err().to_string();
    assert!(
        err.contains("hmac_secret_ref must be `service:account`") && err.contains("no-colon"),
        "{err}"
    );
}

#[test]
fn a_missing_secret_fails_the_start_naming_the_fix() {
    let _env = no_keychain();
    let p = profile_with(Some("mur-webhook:agent_t"));
    let err = resolve_before_seal(&p, TIMEOUT).unwrap_err().to_string();
    assert!(
        err.contains("HMAC secret missing")
            && err.contains(&format!("mur agent webhook secret-set {}", p.inner.name)),
        "{err}"
    );
}

#[test]
fn parse_ref_splits_on_the_first_colon() {
    assert_eq!(parse_ref("svc:acct:x").unwrap(), ("svc", "acct:x"));
}
