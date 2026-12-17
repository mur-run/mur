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

const SHORT: Duration = Duration::from_millis(50);

fn secret(v: &str) -> SecretString {
    SecretString::from(v.to_string())
}

#[test]
fn nothing_is_read_when_the_webhook_is_off() {
    let p = profile_with(None);
    let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = called.clone();
    let got = resolve_with(&p, TIMEOUT, move |_| {
        seen.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(secret("unused"))
    })
    .unwrap();
    assert!(got.is_none());
    assert!(
        !called.load(std::sync::atomic::Ordering::SeqCst),
        "resolver must not run"
    );
}

#[test]
fn a_found_secret_is_returned_for_the_parsed_ref() {
    use secrecy::ExposeSecret;
    let p = profile_with(Some("mur-webhook:agent_t"));
    let got = resolve_with(&p, TIMEOUT, |r| {
        assert_eq!(
            r,
            SecretRef::Keychain {
                service: "mur-webhook".into(),
                account: "agent_t".into()
            }
        );
        Ok(secret("s3cret-for-test"))
    })
    .unwrap()
    .expect("webhook is on, so a secret is returned");
    assert_eq!(got.expose_secret(), "s3cret-for-test");
}

#[test]
fn a_ref_without_a_colon_keeps_its_format_error() {
    let p = profile_with(Some("no-colon"));
    let err = resolve_before_seal(&p, TIMEOUT).unwrap_err().to_string();
    assert_eq!(
        err,
        "transport.webhook.hmac_secret_ref must be `service:account`, got `no-colon`"
    );
}

/// The real `resolve_blocking` path, not a fake: an absent keychain item must
/// still map to the message naming the fix, as `keychain_get` did.
#[test]
fn a_missing_secret_fails_the_start_naming_the_fix() {
    let _env = no_keychain();
    let p = profile_with(Some("mur-webhook:agent_t"));
    let err = resolve_before_seal(&p, TIMEOUT).unwrap_err().to_string();
    assert_eq!(
        err,
        format!(
            "webhook enabled but HMAC secret missing — run `mur agent webhook secret-set {}`",
            p.inner.name
        )
    );
}

#[test]
fn a_backend_error_is_reported_as_itself_not_as_missing() {
    let p = profile_with(Some("svc:acct"));
    let err = resolve_with(&p, TIMEOUT, |_| {
        Err(SecretError::KeychainBackend("locked".into()))
    })
    .unwrap_err();
    assert_eq!(err.to_string(), "read webhook HMAC secret svc:acct");
    assert!(
        matches!(
            err.root_cause().downcast_ref::<SecretError>(),
            Some(SecretError::KeychainBackend(m)) if m == "locked"
        ),
        "{err:#}"
    );
    assert!(!format!("{err:#}").contains("secret-set"), "{err:#}");
}

#[test]
fn a_keychain_that_does_not_answer_fails_the_start() {
    let p = profile_with(Some("svc:acct"));
    // The reader blocks until the test releases it, so the timeout is always
    // observed first — no sleep racing the scheduler.
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let err = resolve_with(&p, SHORT, move |_| {
        let _ = release_rx.recv();
        // Acknowledge from the reader itself, so the test proves the late
        // read resumed after the failure, not merely that it was released.
        let _ = done_tx.send(());
        Ok(secret("too-late"))
    })
    .unwrap_err()
    .to_string();
    assert_eq!(
        err,
        "read webhook HMAC secret svc:acct: the keychain did not answer within 50ms \
         — most likely an authorisation prompt nobody is there to click"
    );
    // Release the read only now, after the failure was returned: its answer
    // goes to a dropped receiver and changes nothing.
    release_tx.send(()).expect("reader still waiting");
    done_rx
        .recv_timeout(TIMEOUT)
        .expect("the late read resumes after the failure");
}

#[test]
fn a_reader_that_dies_is_a_failed_read_not_a_timeout() {
    let p = profile_with(Some("svc:acct"));
    let err = resolve_with(&p, TIMEOUT, |_| panic!("reader blew up"))
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "read webhook HMAC secret svc:acct: the keychain read failed without an answer"
    );
}

#[test]
fn parse_ref_splits_on_the_first_colon() {
    assert_eq!(parse_ref("svc:acct:x").unwrap(), ("svc", "acct:x"));
}
