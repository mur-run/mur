//! #3208: a pair of bound profiles that hold a session for one host is left
//! out of the live session; the others launch, and neither of the pair is
//! touched by that session's write-back.

use super::*;
use crate::cmd::browser::live_state;
use mur_browser::auth::{ProfileMeta, write_meta};
use mur_browser::state::{StateKeyStore, read_state, write_state};

/// Under `c`'s declared domain too, though `c` holds no login there.
const SHARED: &str = "idp.example.com";

#[derive(Default)]
struct MemoryStore(std::sync::Mutex<std::collections::HashMap<String, String>>);
impl StateKeyStore for MemoryStore {
    fn get(&self, account: &str) -> Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(account).cloned())
    }
    fn set(&self, account: &str, value: &str) -> Result<()> {
        self.0.lock().unwrap().insert(account.into(), value.into());
        Ok(())
    }
}

fn origin(host: &str, token: &str) -> String {
    format!(
        r#"{{"origin":"https://{host}","localStorage":[{{"name":"userToken","value":"{token}"}}]}}"#
    )
}

fn document(origins: &[String]) -> String {
    format!(r#"{{"cookies":[],"origins":[{}]}}"#, origins.join(","))
}

/// A profile saved before `state_hosts` was recorded, so nothing refused the
/// binding: logged in at its own host and at every one of `also`.
fn profile(home: &Path, site: &str, domain: &str, also: &[&str], store: &MemoryStore) {
    std::fs::create_dir_all(paths::profile_dir(home, site)).unwrap();
    let mut origins = vec![origin(
        &format!("{site}.example.com"),
        &format!("old-{site}"),
    )];
    origins.extend(also.iter().map(|h| origin(h, &format!("sso-{site}"))));
    let state = document(&origins);
    write_state(&paths::profile_state(home, site), state.as_bytes(), store).unwrap();
    let meta = ProfileMeta {
        url: format!("https://{site}.example.com/login"),
        last_auth: chrono::DateTime::from_timestamp(1_600_000_000, 0).unwrap(),
        earliest_cookie_expires: None,
        allow_domains: vec![domain.into()],
        state_hosts: Vec::new(),
        last_refresh: None,
        writeback_abandoned: None,
    };
    write_meta(&paths::profile_meta(home, site), &meta).unwrap();
}

fn names(sites: &[&str]) -> Vec<String> {
    sites.iter().map(|s| (*s).to_owned()).collect()
}

fn launched_with(injected: &live_state::InjectedState) -> String {
    let arg = injected.arg();
    std::fs::read_to_string(arg.strip_prefix("--storage-state=").unwrap()).unwrap()
}

/// Every file of a profile directory, byte for byte. The lock file is inert.
fn files(home: &Path, site: &str) -> Vec<(String, Vec<u8>)> {
    let mut all: Vec<_> = std::fs::read_dir(paths::profile_dir(home, site))
        .unwrap()
        .flatten()
        .map(|e| {
            let name = e.file_name().into_string().unwrap();
            (name, std::fs::read(e.path()).unwrap())
        })
        .filter(|(name, _)| name != abandon::LOCK_FILE)
        .collect();
    all.sort();
    all
}

fn login(home: &Path, site: &str) -> Vec<u8> {
    std::fs::read(paths::profile_state(home, site)).unwrap()
}

#[tokio::test]
async fn a_conflicting_pair_is_left_out_and_never_written_back() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let store = MemoryStore::default();
    profile(home, "a", "a.example.com", &[SHARED], &store);
    profile(home, "b", "b.example.com", &[SHARED], &store);
    // Declared one level up, so it also covers the pair's own hosts.
    profile(home, "c", "example.com", &[], &store);
    let profiles = names(&["a", "b", "c"]);
    let logins = (login(home, "a"), login(home, "b"));

    let mut injected = live_state::prepare(home, &profiles, &store)
        .expect("one conflicting pair must not stop the browser")
        .unwrap();
    let state = launched_with(&injected);
    assert!(state.contains("old-c"), "{state}");
    for gone in ["old-a", "old-b", "sso-a", "sso-b"] {
        assert!(!state.contains(gone), "{gone} was loaded: {state}");
    }

    // The launch itself only records the hosts, which makes the conflict
    // visible to `mur browser status`; the write-back changes nothing.
    assert_eq!((login(home, "a"), login(home, "b")), logins);
    for site in ["a", "b"] {
        let meta = read_profile_meta(&paths::profile_meta(home, site)).unwrap();
        assert!(meta.state_hosts.contains(&SHARED.to_owned()), "{meta:?}");
    }
    let before = (files(home, "a"), files(home, "b"));

    // The user logs in to the left-out sites by hand inside the session.
    let export_doc = document(&[
        origin("a.example.com", "new-a"),
        origin("b.example.com", "new-b"),
        origin("c.example.com", "new-c"),
        origin(SHARED, "new-sso"),
    ]);
    around_session(
        home,
        &profiles,
        Some(&mut injected),
        &store,
        |export| async move {
            std::fs::write(export.expect("c is written back"), export_doc)?;
            Ok(())
        },
    )
    .await
    .unwrap();

    assert_eq!((files(home, "a"), files(home, "b")), before);
    let c = read_state(&paths::profile_state(home, "c"), &store).unwrap();
    let c = String::from_utf8(c).unwrap();
    assert!(c.contains("new-c"), "c still refreshes: {c}");
    assert!(
        !c.contains("new-a") && !c.contains("new-b") && !c.contains("new-sso"),
        "a left-out site's login was saved inside c: {c}"
    );
}

#[tokio::test]
async fn every_profile_in_conflict_starts_logged_out_and_saves_nothing() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let store = MemoryStore::default();
    profile(home, "a", "a.example.com", &[SHARED], &store);
    profile(home, "b", "b.example.com", &[SHARED], &store);
    let profiles = names(&["a", "b"]);
    let logins = (login(home, "a"), login(home, "b"));

    let mut injected = live_state::prepare(home, &profiles, &store)
        .expect("the browser starts without a login")
        .unwrap();
    let state: serde_json::Value = serde_json::from_str(&launched_with(&injected)).unwrap();
    assert_eq!(state, serde_json::json!({"cookies": [], "origins": []}));
    assert_eq!((login(home, "a"), login(home, "b")), logins);
    let before = (files(home, "a"), files(home, "b"));

    around_session(
        home,
        &profiles,
        Some(&mut injected),
        &store,
        |export| async move {
            assert!(export.is_none(), "nothing to save, so nothing is exported");
            Ok(())
        },
    )
    .await
    .unwrap();
    assert_eq!((files(home, "a"), files(home, "b")), before);
}
