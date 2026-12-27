//! `--bind <agent> --replace` excuses a conflict only when the bind that
//! follows the save would really drop the conflicting profile.

use std::fs;
use std::path::Path;

use mur_common::AgentProfile;
use mur_common::agent::{McpNetMode, McpServerNetwork};

use super::*;
use crate::cmd::browser::live_entry::set_profiles;

/// The new login of `app.example.com`: an SSO cookie on the parent domain.
const NEW_STATE: &[u8] =
    br#"{"cookies":[{"name":"s","value":"v","domain":".example.com","path":"/"}],"origins":[]}"#;

fn saved(home: &Path, site: &str) {
    let path = mur_browser::paths::profile_meta(home, site);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        format!(
            "url: https://{site}/\nlast_auth: 2026-01-01T00:00:00Z\n\
             allow_domains: [{site}]\nstate_hosts: [{site}]\n"
        ),
    )
    .unwrap();
}

/// `agent` launches with `app` and `auth`, which the new login conflicts with.
fn agent(home: &Path, name: &str, mode: McpNetMode, allow: &[&str], deny: &[&str]) {
    let mut e: McpServerEntry = serde_json::from_value(
        serde_json::json!({ "name": "browser", "command": "mur", "args": ["browser", "live"] }),
    )
    .unwrap();
    let list = |hosts: &[&str]| hosts.iter().map(|h| h.to_string()).collect::<Vec<_>>();
    e.network = Some(McpServerNetwork {
        mode,
        allow_hosts: list(allow),
        deny_hosts: list(deny),
        authorization: None,
    });
    set_profiles(&mut e, &list(&["app.example.com", "auth.example.com"]));
    let mut p = AgentProfile::default_for_tests();
    p.name = name.into();
    p.mcp_servers = vec![e];
    let dir = home.join("agents").join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("profile.yaml"),
        serde_yaml_ng::to_string(&p).unwrap(),
    )
    .unwrap();
}

fn home() -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    saved(t.path(), "app.example.com");
    saved(t.path(), "auth.example.com");
    t
}

fn rebind(home: &Path, agent: &str, domains: &[&str]) -> Result<()> {
    let drops = Drops::Rebind {
        agent: agent.into(),
        domains: domains.iter().map(|d| d.to_string()).collect(),
    };
    check(home, "app.example.com", NEW_STATE, Some(&drops))
}

#[test]
fn replace_is_let_through_when_the_bind_would_drop_the_conflict() {
    let t = home();
    agent(
        t.path(),
        "a",
        McpNetMode::Restricted,
        &["app.example.com"],
        &[],
    );
    // Without `--replace` this is the conflict the check exists for.
    assert!(check(t.path(), "app.example.com", NEW_STATE, None).is_err());
    rebind(t.path(), "a", &["app.example.com"]).unwrap();
}

#[test]
fn replace_is_refused_when_the_entry_does_not_allow_a_new_domain() {
    let t = home();
    agent(
        t.path(),
        "a",
        McpNetMode::Restricted,
        &["app.example.com"],
        &[],
    );
    let err = rebind(t.path(), "a", &["app.example.com", "new.test"])
        .unwrap_err()
        .to_string();
    assert!(err.contains("allow_hosts lacks new.test"), "{err}");
    assert!(err.contains("not saved"), "{err}");
}

#[test]
fn replace_is_refused_when_the_entry_denies_the_domain() {
    let t = home();
    agent(
        t.path(),
        "a",
        McpNetMode::BroadAudited,
        &[],
        &["app.example.com"],
    );
    let err = rebind(t.path(), "a", &["app.example.com"])
        .unwrap_err()
        .to_string();
    assert!(err.contains("deny_hosts blocks app.example.com"), "{err}");
}

/// `--bind a --replace` changes only `a`.
#[test]
fn replace_on_one_agent_does_not_excuse_another() {
    let t = home();
    agent(
        t.path(),
        "a",
        McpNetMode::Restricted,
        &["app.example.com"],
        &[],
    );
    agent(
        t.path(),
        "b",
        McpNetMode::Restricted,
        &["app.example.com"],
        &[],
    );
    let err = rebind(t.path(), "a", &["app.example.com"])
        .unwrap_err()
        .to_string();
    assert!(err.contains("b launches with"), "{err}");
}
