//! #3186: a login over a bound profile is checked against the profiles it
//! launches with before it is saved. Saved first and refused after, the new
//! state would already be what the next launch merges, and fails on.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mur_browser::state::StateKeyStore;

use super::super::super::login::save_login;
use super::*;
use crate::cmd::browser::live_entry::set_profiles;

const MINE: &str = "gitea.example-3000";
/// The new login also holds the identity provider `other` is signed in to.
const NEW_STATE: &[u8] =
    br#"{"cookies":[{"name":"sid","value":"v","domain":".idp.test","path":"/"}],"origins":[]}"#;

#[derive(Default)]
struct MemoryStore(Mutex<HashMap<String, String>>);
impl StateKeyStore for MemoryStore {
    fn get(&self, account: &str) -> Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(account).cloned())
    }
    fn set(&self, account: &str, value: &str) -> Result<()> {
        self.0.lock().unwrap().insert(account.into(), value.into());
        Ok(())
    }
}

struct AnyPort;
impl PortOps for AnyPort {
    fn open(&mut self, _: u16) -> Result<String> {
        Ok(String::new())
    }
}

/// `asker` launches with [`MINE`] and `other`, which merge today.
fn bound_pair(home: &Path) {
    saved(home, MINE, None);
    saved(home, "other", None);
    fs::write(
        paths::profile_meta(home, "other"),
        "url: https://other.example/\nlast_auth: 2026-01-01T00:00:00Z\nstate_hosts: [idp.test]\n",
    )
    .unwrap();
    asker(home, true);
    bind(home, "asker", &[MINE, "other"]);
}

fn bind(home: &Path, agent: &str, profiles: &[&str]) {
    let path = home.join("agents").join(agent).join("profile.yaml");
    let mut p: AgentProfile = serde_yaml_ng::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let names: Vec<String> = profiles.iter().map(|s| s.to_string()).collect();
    set_profiles(&mut p.mcp_servers[0], &names);
    let net = p.mcp_servers[0].network.as_mut().unwrap();
    net.allow_hosts.push("gitea.example".into());
    fs::write(path, serde_yaml_ng::to_string(&p).unwrap()).unwrap();
}

async fn log_in_again(home: &Path, replace: bool) -> Result<Settled> {
    let s = show(home, "asker", &site()).unwrap();
    let mut ops = Saves(s.snapshot.clone());
    settle_with(
        home,
        &s,
        Pick::Login {
            name: None,
            reauth: true,
            replace,
        },
        true,
        async |plan: &LoginPlan, _: &mut (dyn FnMut(String) + Send)| {
            save_login(
                home,
                plan,
                NEW_STATE,
                &MemoryStore::default(),
                Utc::now(),
                Instant::now() + Duration::from_secs(2),
            )
            .map(|_| ())
        },
        &mut |_| {},
        &mut ops,
        &mut AnyPort,
    )
    .await
}

fn untouched(home: &Path, meta: &str) {
    assert_eq!(
        fs::read(paths::profile_state(home, MINE)).unwrap(),
        b"encrypted",
        "the old login was overwritten"
    );
    assert_eq!(
        fs::read_to_string(paths::profile_meta(home, MINE)).unwrap(),
        meta
    );
}

#[tokio::test]
async fn a_login_that_would_break_the_agents_launch_keeps_the_old_one() {
    let t = tempfile::tempdir().unwrap();
    bound_pair(t.path());
    let meta = fs::read_to_string(paths::profile_meta(t.path(), MINE)).unwrap();
    let got = log_in_again(t.path(), false).await;
    untouched(t.path(), &meta);
    let err = got.unwrap_err().to_string();
    assert!(err.contains("idp.test") && err.contains("other"), "{err}");
    assert_eq!(pending(t.path(), "asker").len(), 1, "request kept");
}

/// The profile is shared: the agent that breaks need not be the one asking.
#[tokio::test]
async fn a_login_that_would_break_another_agents_launch_keeps_the_old_one() {
    let t = tempfile::tempdir().unwrap();
    bound_pair(t.path());
    let agents = t.path().join("agents");
    fs::create_dir_all(agents.join("sharer")).unwrap();
    let yaml = fs::read_to_string(agents.join("asker/profile.yaml")).unwrap();
    fs::write(
        agents.join("sharer/profile.yaml"),
        yaml.replace("name: asker", "name: sharer"),
    )
    .unwrap();
    bind(t.path(), "asker", &[MINE]);
    let meta = fs::read_to_string(paths::profile_meta(t.path(), MINE)).unwrap();
    let got = log_in_again(t.path(), false).await;
    untouched(t.path(), &meta);
    let err = got.unwrap_err().to_string();
    assert!(err.contains("sharer"), "{err}");
}

#[tokio::test]
async fn a_login_sharing_no_host_with_its_neighbours_is_saved() {
    let t = tempfile::tempdir().unwrap();
    bound_pair(t.path());
    bind(t.path(), "asker", &[MINE]);
    let got = log_in_again(t.path(), false).await.unwrap();
    assert!(matches!(got.answered, Answered::Done { .. }), "{got:?}");
    assert_ne!(
        fs::read(paths::profile_state(t.path(), MINE)).unwrap(),
        b"encrypted"
    );
}

/// `--replace` covers the profile the card named, and only that one.
#[tokio::test]
async fn replace_saves_over_the_named_conflict_but_not_a_new_one() {
    let t = tempfile::tempdir().unwrap();
    bound_pair(t.path());
    // `other` already overlaps by declared domain, so the card names it.
    fs::write(
        paths::profile_meta(t.path(), "other"),
        "url: https://gitea.example/\nlast_auth: 2026-01-01T00:00:00Z\nstate_hosts: [idp.test]\n",
    )
    .unwrap();
    saved(t.path(), "third", None);
    fs::write(
        paths::profile_meta(t.path(), "third"),
        "url: https://third.example/\nlast_auth: 2026-01-01T00:00:00Z\nstate_hosts: [idp.test]\n",
    )
    .unwrap();
    bind(t.path(), "asker", &[MINE, "other", "third"]);
    let agent = t.path().join("agents/asker/profile.yaml");
    let mut p: AgentProfile =
        serde_yaml_ng::from_str(&fs::read_to_string(&agent).unwrap()).unwrap();
    let net = p.mcp_servers[0].network.as_mut().unwrap();
    net.allow_hosts = vec![
        "other.example".into(),
        "gitea.example".into(),
        "third.example".into(),
    ];
    fs::write(&agent, serde_yaml_ng::to_string(&p).unwrap()).unwrap();
    let meta = fs::read_to_string(paths::profile_meta(t.path(), MINE)).unwrap();
    let err = log_in_again(t.path(), true).await.unwrap_err().to_string();
    assert!(err.contains("third"), "{err}");
    untouched(t.path(), &meta);

    bind(t.path(), "asker", &[MINE, "other"]);
    let got = log_in_again(t.path(), true).await.unwrap();
    assert!(matches!(got.answered, Answered::Done { .. }), "{got:?}");
}

/// The card's answer writes only against the entries it was read from. If
/// they change during the login it drops nothing, so the conflict stands.
#[tokio::test]
async fn an_entry_edited_during_a_replacing_login_keeps_the_old_one() {
    let t = tempfile::tempdir().unwrap();
    bound_pair(t.path());
    // Overlaps by declared domain, so the card names it.
    fs::write(
        paths::profile_meta(t.path(), "other"),
        "url: https://gitea.example/\nlast_auth: 2026-01-01T00:00:00Z\nstate_hosts: [idp.test]\n",
    )
    .unwrap();
    let meta = fs::read_to_string(paths::profile_meta(t.path(), MINE)).unwrap();
    let s = show(t.path(), "asker", &site()).unwrap();
    let got = settle_with(
        t.path(),
        &s,
        Pick::Login {
            name: None,
            reauth: true,
            replace: true,
        },
        true,
        async |plan: &LoginPlan, _: &mut (dyn FnMut(String) + Send)| {
            // Another terminal edits the entry while the user signs in.
            bind(t.path(), "asker", &[MINE, "other"]);
            save_login(
                t.path(),
                plan,
                NEW_STATE,
                &MemoryStore::default(),
                Utc::now(),
                Instant::now() + Duration::from_secs(2),
            )
            .map(|_| ())
        },
        &mut |_| {},
        &mut Saves(s.snapshot.clone()),
        &mut AnyPort,
    )
    .await;
    untouched(t.path(), &meta);
    let err = got.unwrap_err().to_string();
    assert!(err.contains("changed"), "{err}");
    assert_eq!(pending(t.path(), "asker").len(), 1, "request kept");
}
