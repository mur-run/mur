use super::*;

/// The runtime's own profile fixture, with the webhook switched on or off.
fn profile_with(webhook: Option<&str>) -> Profile {
    let dir = tempfile::tempdir().unwrap();
    let agent_home = dir.path().join("agents").join("agent_t");
    std::fs::create_dir_all(&agent_home).unwrap();
    let mut yaml: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(include_str!("../../tests/fixtures/profile_stdio.yaml")).unwrap();
    if let Some(secret_ref) = webhook {
        // Built as a value, not by splicing text into YAML: a Windows path
        // (`file:C:\Users\...`) inside a double-quoted scalar parses `\U` as
        // an escape.
        let mut webhook: serde_yaml_ng::Value =
            serde_yaml_ng::from_str("{ enabled: true, bind: \"127.0.0.1\", port: 0 }").unwrap();
        webhook["hmac_secret_ref"] = serde_yaml_ng::Value::String(secret_ref.to_string());
        yaml["transport"]["webhook"] = webhook;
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
        "transport.webhook.hmac_secret_ref must be `service:account`, `env:VAR`, \
         `file:/path` or `keychain:service/account`"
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

fn keychain(service: &str, account: &str) -> SecretRef {
    SecretRef::Keychain {
        service: service.into(),
        account: account.into(),
    }
}

#[test]
fn parse_ref_splits_on_the_first_colon() {
    assert_eq!(parse_ref("svc:acct:x").unwrap(), keychain("svc", "acct:x"));
}

/// What `mur agent webhook enable` writes must keep meaning the keychain.
#[test]
fn parse_ref_reads_the_cli_written_form_as_the_keychain() {
    assert_eq!(
        parse_ref("mur-agent:coach/WEBHOOK_HMAC").unwrap(),
        keychain("mur-agent", "coach/WEBHOOK_HMAC")
    );
}

#[test]
fn parse_ref_accepts_secret_ref_schemes() {
    assert_eq!(
        parse_ref("env:HOOK_KEY").unwrap(),
        SecretRef::Env("HOOK_KEY".into())
    );
    assert_eq!(
        parse_ref("file:/run/secrets/hook").unwrap(),
        SecretRef::File("/run/secrets/hook".into())
    );
    assert_eq!(
        parse_ref("keychain:svc/acct").unwrap(),
        keychain("svc", "acct")
    );
}

/// A legacy `service:account` ref whose service is a scheme name now reads
/// as that scheme; the `keychain:` form is how it keeps meaning the keychain.
#[test]
fn a_scheme_named_service_is_reached_through_the_keychain_form() {
    assert_eq!(
        parse_ref("env:production").unwrap(),
        SecretRef::Env("production".into())
    );
    assert_eq!(
        parse_ref("keychain:env/production").unwrap(),
        keychain("env", "production")
    );
    assert_eq!(parse_ref("file:x").unwrap(), SecretRef::File("x".into()));
    assert_eq!(parse_ref("keychain:file/x").unwrap(), keychain("file", "x"));
    assert_eq!(
        parse_ref("keychain:keychain/production").unwrap(),
        keychain("keychain", "production")
    );
    // `cmd:production` is refused outright; the keychain form still reaches it.
    assert!(parse_ref("cmd:production").is_err());
    assert_eq!(
        parse_ref("keychain:cmd/production").unwrap(),
        keychain("cmd", "production")
    );
}

#[test]
fn parse_ref_keeps_the_secret_ref_syntax_error() {
    let err = parse_ref("keychain:no-slash").unwrap_err().to_string();
    assert_eq!(
        err,
        "transport.webhook.hmac_secret_ref: invalid SecretRef syntax: \
         keychain ref needs `keychain:service/account`"
    );
}

#[test]
fn a_malformed_ref_is_not_quoted() {
    for pasted in ["hunter2", "keychain:hunter2"] {
        let err = format!("{:?}", parse_ref(pasted).unwrap_err());
        assert!(err.contains("hmac_secret_ref"), "{err}");
        assert!(!err.contains("hunter2"), "{err}");
    }
}

/// The read runs on a pre-seal leaf thread that must never spawn a child.
#[test]
fn parse_ref_refuses_a_cmd_ref() {
    let err = parse_ref("cmd:vault read --token=x")
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "transport.webhook.hmac_secret_ref cannot be a `cmd:` ref: the webhook secret is \
         read before the sandbox seal, where no child process may be spawned"
    );
    assert!(!err.contains("token"), "{err}");
}

/// The real resolver: an `env:` ref reads the variable, with no keychain.
#[test]
fn an_env_ref_is_read_without_the_keychain() {
    use secrecy::ExposeSecret;
    const VAR: &str = "MUR_TEST_WEBHOOK_SECRET_2927_SET";
    let mut env = no_keychain();
    env.set_var(VAR, "from-env");
    let p = profile_with(Some(&format!("env:{VAR}")));
    let got = resolve_before_seal(&p, TIMEOUT)
        .unwrap()
        .expect("webhook on");
    assert_eq!(got.expose_secret(), "from-env");
}

/// An unset variable is not a missing keychain item: `secret-set` would not
/// fix it, so the error must not name it.
#[test]
fn an_unset_env_ref_is_reported_as_itself() {
    const VAR: &str = "MUR_TEST_WEBHOOK_SECRET_2927_UNSET";
    let mut env = no_keychain();
    env.unset_var(VAR);
    let p = profile_with(Some(&format!("env:{VAR}")));
    let err = resolve_before_seal(&p, TIMEOUT).unwrap_err();
    assert_eq!(
        err.to_string(),
        format!("read webhook HMAC secret env:{VAR}")
    );
    assert!(
        matches!(
            err.root_cause().downcast_ref::<SecretError>(),
            Some(SecretError::EnvNotSet(v)) if v == VAR
        ),
        "{err:#}"
    );
    assert!(!format!("{err:#}").contains("secret-set"), "{err:#}");
}

/// A set-but-empty variable is a key anyone can sign with: refuse to start,
/// and never echo a value.
#[test]
fn an_empty_env_secret_fails_the_start() {
    const VAR: &str = "MUR_TEST_WEBHOOK_SECRET_2927_EMPTY";
    let mut env = no_keychain();
    env.set_var(VAR, "");
    let p = profile_with(Some(&format!("env:{VAR}")));
    let err = resolve_before_seal(&p, TIMEOUT).unwrap_err().to_string();
    assert!(
        err.starts_with(&format!(
            "read webhook HMAC secret env:{VAR}: the secret is empty"
        )),
        "{err}"
    );
}

/// A blank or newline-only file resolves to "" and must be refused the same way.
#[test]
fn a_blank_file_secret_fails_the_start() {
    let _env = no_keychain();
    let dir = tempfile::tempdir().unwrap();
    for (name, body) in [("empty", ""), ("newline", "\n"), ("spaces", "  \n")] {
        let path = dir.path().join(name);
        std::fs::write(&path, body).unwrap();
        // `file:` refuses group/world-readable files before reading them.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let p = profile_with(Some(&format!("file:{}", path.display())));
        let err = resolve_before_seal(&p, TIMEOUT).unwrap_err().to_string();
        assert!(err.contains("the secret is empty"), "{name}: {err}");
    }
}

/// A `file:` path is shell-expanded before it is read, so an error quoting the
/// expanded path would leak any variable in it. The whole chain must carry the
/// ref as written, never the value.
#[test]
fn a_file_error_never_shows_the_expanded_path() {
    const VAR: &str = "MUR_TEST_WEBHOOK_SECRET_2927_LEAK";
    const SENTINEL: &str = "sentinel-value-must-not-appear";
    let mut env = no_keychain();
    env.set_var(VAR, SENTINEL);
    let dir = tempfile::tempdir().unwrap();
    // Missing file (FileRead) and, on unix, a world-readable one (FileMode).
    // The missing one sits under a directory that is never created, so it
    // cannot collide with the file the FileMode case writes below.
    let missing = format!("file:{}/absent/${{{VAR}}}", dir.path().display());
    let mut refs = vec![(missing, "cannot read the file")];
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.path().join(SENTINEL);
        std::fs::write(&path, "k").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        refs.push((
            format!("file:{}/${{{VAR}}}", dir.path().display()),
            "the file's mode is not 0600",
        ));
    }
    for (r, kind) in refs {
        let p = profile_with(Some(&r));
        let err = resolve_before_seal(&p, TIMEOUT).unwrap_err();
        let chain = format!("{err:#} / {err:?}");
        assert!(!chain.contains(SENTINEL), "{chain}");
        assert!(chain.contains(&format!("${{{VAR}}}")), "{chain}");
        // Each case must reach the error kind it is named for.
        assert!(chain.contains(kind), "expected {kind:?}: {chain}");
    }
}
