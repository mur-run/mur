/// A command line is exactly where an inline credential lives, and pattern
/// redaction does not cover it: `redact_secrets` matches known key shapes
/// and `--token=anything` is none of them. The arguments go structurally.
#[test]
fn a_command_reference_hides_its_arguments() {
    let r = SecretRef::Cmd("vault read -field=key secret/x --token=orgtok123".into());
    let label = r.label();
    assert!(label.starts_with("cmd:vault"), "{label}");
    assert!(!label.contains("orgtok123"), "{label}");
    assert!(label.contains("arguments hidden"), "{label}");
}

/// …but a bare command has nothing to hide, and saying "arguments hidden"
/// when there are none is its own small lie.
#[test]
fn a_bare_command_reference_is_shown_whole() {
    assert_eq!(SecretRef::Cmd("get-key".into()).label(), "cmd:get-key");
}

/// A key pasted after a prefix parses as a reference, and must not be shown.
#[test]
fn a_key_pasted_after_a_prefix_is_hidden() {
    for key in ["sk-proj-hunter2", "hunter2", "AKIAIOSFODNN7EXAMPLE", ""] {
        assert!(env_name_label(key).contains("hidden"), "{key}");
        for prefix in ["env", "file"] {
            let r: SecretRef = format!("{prefix}:{key}").parse().unwrap();
            let label = r.label();
            assert!(label.starts_with(&format!("{prefix}:(hidden")), "{label}");
            assert!(key.is_empty() || !label.contains(key), "{label}");
        }
    }
}

/// What reads as a name or a path identifies the entry, so it stays.
#[test]
fn the_other_forms_are_unchanged() {
    for r in [
        SecretRef::Env("ANTHROPIC_API_KEY".into()),
        SecretRef::Env("TOKEN".into()),
        SecretRef::File("/home/d/.mur/secrets/k".into()),
        SecretRef::File("~/.mur/secrets/k".into()),
        SecretRef::Keychain {
            service: "mur".into(),
            account: "anthropic".into(),
        },
    ] {
        assert_eq!(r.label(), r.to_string(), "{r}");
    }
}

use super::*;
use serde_yaml_ng as yaml;

#[test]
fn parses_env_form() {
    let s: SecretRef = yaml::from_str("env:ANTHROPIC_API_KEY").unwrap();
    assert_eq!(s, SecretRef::Env("ANTHROPIC_API_KEY".into()));
}

#[test]
fn parses_keychain_form() {
    let s: SecretRef = yaml::from_str("keychain:mur/anthropic-oauth").unwrap();
    assert_eq!(
        s,
        SecretRef::Keychain {
            service: "mur".into(),
            account: "anthropic-oauth".into()
        }
    );
}

#[test]
fn parses_file_form() {
    let s: SecretRef = yaml::from_str("file:/tmp/foo.age").unwrap();
    assert_eq!(s, SecretRef::File(PathBuf::from("/tmp/foo.age")));
}

#[test]
fn parses_cmd_form() {
    let s: SecretRef = yaml::from_str("cmd:op read op://vault/item/field").unwrap();
    assert_eq!(s, SecretRef::Cmd("op read op://vault/item/field".into()));
}

#[test]
fn rejects_unknown_scheme() {
    let r: Result<SecretRef, _> = yaml::from_str("plain:supersecret");
    assert!(r.is_err());
}

/// A key pasted in place of a ref must not come back in the error.
#[test]
fn a_parse_error_never_quotes_the_input() {
    for (input, why) in [
        ("sk-hunter2", "missing scheme"),
        ("hunter2:tail", "unknown scheme"),
        ("keychain:hunter2", "needs `keychain:service/account`"),
    ] {
        let e = input.parse::<SecretRef>().unwrap_err();
        for text in [format!("{e}"), format!("{e:?}")] {
            assert!(text.contains(why), "{text}");
            assert!(!text.contains("hunter2"), "{text}");
        }
    }
}

#[tokio::test]
async fn an_unbalanced_cmd_ref_is_not_quoted() {
    let e = SecretRef::Cmd("vault --token='hunter2".into())
        .resolve()
        .await
        .unwrap_err();
    let text = format!("{e} {e:?}");
    assert!(text.contains("split cmd"), "{text}");
    assert!(!text.contains("hunter2"), "{text}");
}

#[test]
fn round_trip_serde() {
    let cases = [
        "env:X",
        "keychain:svc/acct",
        "file:/p",
        "cmd:bin --flag arg",
    ];
    for s in cases {
        let parsed: SecretRef = yaml::from_str(s).unwrap();
        let back = yaml::to_string(&parsed).unwrap();
        // serde-yaml adds a trailing newline / quoting. Strip and compare.
        let normalized = back
            .trim()
            .trim_matches(|c: char| c == '"' || c == '\'')
            .to_string();
        let reparsed: SecretRef = yaml::from_str(&normalized).unwrap();
        assert_eq!(parsed, reparsed, "round-trip drift for {s}");
    }
}

/// A key pasted after a valid prefix parses as a reference, so it is the
/// failure to resolve it that must not quote it.
#[tokio::test]
async fn log_reason_never_quotes_the_reference() {
    for text in [
        "env:sk-hunter2",
        "file:/nonexistent/sk-hunter2",
        "file:sk-hunter2",
        "cmd:/nonexistent/sk-hunter2",
    ] {
        let secret: SecretRef = text.parse().unwrap();
        let reason = secret.resolve().await.unwrap_err().log_reason();
        assert!(!reason.contains("hunter2"), "{text}: {reason}");
    }
    let missing = SecretError::KeychainNotFound {
        service: "mur".into(),
        account: "sk-hunter2".into(),
    };
    assert_eq!(missing.log_reason(), "keychain item not found");
}

#[cfg(unix)]
#[tokio::test]
async fn log_reason_for_an_open_file_mode_says_what_to_set() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sk-hunter2");
    std::fs::write(&path, "x").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let reason = SecretRef::File(path)
        .resolve()
        .await
        .unwrap_err()
        .log_reason();
    assert!(!reason.contains("hunter2"), "{reason}");
    assert!(reason.contains("0600"), "{reason}");
}
