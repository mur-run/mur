//! Authentication handoff state machine for headed browser profiles.
//!
//! The transport owns browser I/O; this module owns the narrow lifecycle
//! contract so it cannot save a profile before a human has explicitly taken
//! over and continued after login.

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::{state, state::StateKeyStore};

/// One headed authentication session's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle,
    AgentDriving,
    HumanDriving,
    Verifying,
    Saving,
    Done,
}

/// Metadata stored next to an encrypted browser profile. It intentionally
/// contains no credentials; expiry is informational only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileMeta {
    pub url: String,
    pub last_auth: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub earliest_cookie_expires: Option<DateTime<Utc>>,
    /// Domains this profile may navigate to (see [`crate::guard`]). Empty
    /// means unrestricted, which is also what pre-allowlist meta files load as.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_domains: Vec<String>,
    /// Hosts the saved state holds cookies or web storage for — names only,
    /// recorded at every save so the binder can refuse what the launch merge
    /// would (#3186). Empty for a profile saved before this was recorded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub state_hosts: Vec<String>,
    /// When a finished session last wrote its rotated state back
    /// ([`crate::refresh`]). `last_auth` stays the human login time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refresh: Option<DateTime<Utc>>,
    /// A session's write-back that was dropped, until the user has been told
    /// once ([`crate::abandon`]). An older `mur` drops it on rewrite, which
    /// loses one notice, never the login.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writeback_abandoned: Option<crate::abandon::Abandoned>,
}

/// Persist a verified Playwright storage-state document and its non-secret
/// profile metadata. Metadata is only published after state encryption
/// succeeds, and the handoff reaches `Done` only after both files exist.
/// Without `replace`, a state that already exists when the lock is taken
/// fails the save, so of two concurrent first logins the second cannot
/// silently overwrite the first.
#[allow(clippy::too_many_arguments)] // flat args mirror the handoff steps; see Task 2.5
pub fn save_profile(
    handoff: &mut Handoff,
    state_path: &Path,
    meta_path: &Path,
    storage_state: &[u8],
    url: &str,
    allow_domains: &[String],
    now: DateTime<Utc>,
    store: &impl StateKeyStore,
    replace: bool,
) -> Result<ProfileMeta> {
    let deadline = std::time::Instant::now() + crate::abandon::LOCK_WAIT;
    save_profile_by(
        handoff,
        state_path,
        meta_path,
        storage_state,
        url,
        allow_domains,
        now,
        store,
        replace,
        deadline,
    )
}

/// [`save_profile`] with an explicit lock deadline. State and metadata are
/// published under the profile lock, so a session's write-back cannot land
/// between its watermark check and its write over this login (#2360), and
/// the two files always describe the same login. A lock still held at
/// `deadline` fails the save and writes nothing.
#[allow(clippy::too_many_arguments)]
pub fn save_profile_by(
    handoff: &mut Handoff,
    state_path: &Path,
    meta_path: &Path,
    storage_state: &[u8],
    url: &str,
    allow_domains: &[String],
    now: DateTime<Utc>,
    store: &impl StateKeyStore,
    replace: bool,
    deadline: std::time::Instant,
) -> Result<ProfileMeta> {
    let dir = state_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("profile state path has no parent"))?;
    let _held = crate::abandon::lock_dir(dir, deadline)?.ok_or_else(|| {
        anyhow::anyhow!("browser profile is busy: a session is saving its login; retry in a moment")
    })?;
    // Re-checked under the lock: the caller's check ran before the login.
    if !replace && state_path.exists() {
        bail!("browser profile already has encrypted state; use --reauth to replace it");
    }
    handoff.write_state(state_path, storage_state, store)?;
    let meta = ProfileMeta {
        url: url.to_owned(),
        last_auth: now,
        earliest_cookie_expires: crate::session::session_cookie_expiry(
            storage_state,
            allow_domains,
            now,
        )?,
        allow_domains: allow_domains.to_vec(),
        state_hosts: crate::merge::state_hosts(storage_state)?,
        last_refresh: None,
        writeback_abandoned: None,
    };
    write_meta(meta_path, &meta)?;
    handoff.saved()?;
    Ok(meta)
}

/// Record `hosts` as `site`'s `state_hosts` when its metadata has none: a
/// profile saved before they were recorded (#3186) is otherwise invisible to
/// the binder and to `mur browser status` until its next save.
pub fn backfill_state_hosts(
    mur_home: &Path,
    site: &str,
    hosts: &[String],
    deadline: std::time::Instant,
) -> Result<()> {
    let _held = crate::abandon::lock(mur_home, site, deadline)?
        .ok_or_else(|| anyhow::anyhow!("browser profile {site:?} is busy"))?;
    let path = crate::paths::profile_meta(mur_home, site);
    let mut meta: ProfileMeta = serde_yaml::from_str(&std::fs::read_to_string(&path)?)?;
    if !meta.state_hosts.is_empty() {
        return Ok(());
    }
    meta.state_hosts = hosts.to_vec();
    write_meta(&path, &meta)
}

/// Atomically write non-secret profile metadata with owner-only permissions.
pub fn write_meta(path: &Path, meta: &ProfileMeta) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("profile metadata path has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let yaml = serde_yaml::to_string(meta)?;
    let temp = parent.join(format!(".meta-{}.tmp", uuid::Uuid::new_v4().simple()));
    std::fs::write(&temp, yaml)?;
    #[cfg(unix)]
    std::fs::set_permissions(&temp, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    std::fs::rename(&temp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })?;
    Ok(())
}

/// State machine guarding an authentication handoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handoff {
    phase: Phase,
}

impl Default for Handoff {
    fn default() -> Self {
        Self::new()
    }
}

impl Handoff {
    pub fn new() -> Self {
        Self { phase: Phase::Idle }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// Browser launch and initial navigation completed.
    pub fn start(&mut self) -> Result<()> {
        self.transition(Phase::Idle, Phase::AgentDriving, "start authentication")
    }

    /// The browser is exclusively controlled by the person signing in.
    pub fn handoff(&mut self) -> Result<()> {
        self.transition(Phase::AgentDriving, Phase::HumanDriving, "handoff to human")
    }

    /// The person confirmed that login is complete; only verification is next.
    pub fn continue_after_login(&mut self) -> Result<()> {
        self.transition(
            Phase::HumanDriving,
            Phase::Verifying,
            "continue after login",
        )
    }

    /// A verification snapshot proved the session is authenticated.
    pub fn verified(&mut self) -> Result<()> {
        self.transition(Phase::Verifying, Phase::Saving, "save authenticated state")
    }

    /// Verification did not prove login; return control to the person.
    pub fn verification_failed(&mut self) -> Result<()> {
        self.transition(Phase::Verifying, Phase::HumanDriving, "return to human")
    }

    /// The encrypted state and metadata were written successfully.
    pub fn saved(&mut self) -> Result<()> {
        self.transition(Phase::Saving, Phase::Done, "finish authentication")
    }

    /// Encrypt a verified Playwright storage-state JSON document without
    /// advancing the lifecycle; `save_profile` uses this before metadata.
    fn write_state(
        &mut self,
        path: &Path,
        storage_state: &[u8],
        store: &impl StateKeyStore,
    ) -> Result<()> {
        if self.phase != Phase::Saving {
            bail!(
                "cannot save authenticated state while authentication is {:?}; expected {:?}",
                self.phase,
                Phase::Saving
            );
        }
        validate_storage_state(storage_state)?;
        state::write_state(path, storage_state, store)
    }

    /// Persist a verified Playwright storage-state JSON document. This is the
    /// sole state-machine path that writes browser credentials to disk.
    pub fn save_state(
        &mut self,
        path: &Path,
        storage_state: &[u8],
        store: &impl StateKeyStore,
    ) -> Result<()> {
        self.write_state(path, storage_state, store)?;
        self.saved()
    }

    fn transition(&mut self, expected: Phase, next: Phase, action: &str) -> Result<()> {
        if self.phase != expected {
            bail!(
                "cannot {action} while authentication is {:?}; expected {:?}",
                self.phase,
                expected
            );
        }
        self.phase = next;
        Ok(())
    }
}

/// Validate the subset of Playwright's `storageState` schema that proves a
/// browser transport actually captured a storage-state document. Arbitrary
/// JSON (for example `{}`) must never become a reusable authenticated profile.
pub(crate) fn validate_storage_state(storage_state: &[u8]) -> Result<()> {
    let value: serde_json::Value = serde_json::from_slice(storage_state)
        .map_err(|error| anyhow::anyhow!("browser storage state is not valid JSON: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("browser storage state must be a JSON object"))?;
    for field in ["cookies", "origins"] {
        if !object.get(field).is_some_and(serde_json::Value::is_array) {
            bail!("browser storage state must contain an array field {field:?}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticated_state_can_only_be_saved_after_human_handoff_and_verification() {
        let mut handoff = Handoff::new();
        assert!(handoff.saved().is_err());
        handoff.start().unwrap();
        assert!(handoff.continue_after_login().is_err());
        handoff.handoff().unwrap();
        handoff.continue_after_login().unwrap();
        handoff.verified().unwrap();
        handoff.saved().unwrap();
        assert_eq!(handoff.phase(), Phase::Done);
    }

    #[test]
    fn failed_verification_returns_to_human_control() {
        let mut handoff = Handoff::new();
        handoff.start().unwrap();
        handoff.handoff().unwrap();
        handoff.continue_after_login().unwrap();
        handoff.verification_failed().unwrap();
        assert_eq!(handoff.phase(), Phase::HumanDriving);
    }

    #[test]
    fn save_state_requires_verification_and_encrypts_valid_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json.age");
        let store = MemoryStore::default();
        let mut handoff = Handoff::new();
        handoff.start().unwrap();
        handoff.handoff().unwrap();
        handoff.continue_after_login().unwrap();
        assert!(handoff.save_state(&path, br#"{}"#, &store).is_err());
        handoff.verified().unwrap();
        handoff
            .save_state(&path, br#"{"cookies":[],"origins":[]}"#, &store)
            .unwrap();
        assert_eq!(handoff.phase(), Phase::Done);
        assert_eq!(
            state::read_state(&path, &store).unwrap(),
            br#"{"cookies":[],"origins":[]}"#
        );
    }

    #[test]
    fn save_state_rejects_json_that_is_not_playwright_storage_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json.age");
        let store = MemoryStore::default();
        let mut handoff = Handoff::new();
        handoff.start().unwrap();
        handoff.handoff().unwrap();
        handoff.continue_after_login().unwrap();
        handoff.verified().unwrap();

        for invalid in [
            br#"[]"#.as_slice(),
            br#"{"cookies":[]}"#,
            br#"{"origins":{}}"#,
        ] {
            assert!(handoff.save_state(&path, invalid, &store).is_err());
            assert_eq!(handoff.phase(), Phase::Saving);
        }
    }

    #[test]
    fn save_profile_writes_non_secret_metadata_after_encryption() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("state.json.age");
        let meta_path = dir.path().join("meta.yaml");
        let store = MemoryStore::default();
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mut handoff = Handoff::new();
        handoff.start().unwrap();
        handoff.handoff().unwrap();
        handoff.continue_after_login().unwrap();
        handoff.verified().unwrap();
        let state = br#"{"cookies":[{"name":"sid","domain":"example.test","expires":1700100000},{"name":"__cf_bm","domain":".example.test","expires":1700001800}],"origins":[]}"#;

        let meta = save_profile(
            &mut handoff,
            &state_path,
            &meta_path,
            state,
            "https://example.test/login",
            &["example.test".to_owned()],
            now,
            &store,
            false,
        )
        .unwrap();

        assert_eq!(handoff.phase(), Phase::Done);
        assert_eq!(meta.url, "https://example.test/login");
        assert_eq!(
            meta.earliest_cookie_expires,
            DateTime::from_timestamp(1_700_100_000, 0)
        );
        let on_disk = std::fs::read_to_string(meta_path).unwrap();
        assert!(on_disk.contains("https://example.test/login"));
        assert!(!on_disk.contains("cookies"));
        assert_eq!(meta.allow_domains, vec!["example.test".to_owned()]);
        assert!(on_disk.contains("allow_domains"), "{on_disk}");
    }

    #[test]
    fn meta_without_allow_domains_still_loads() {
        // Shape written by profiles created before the allowlist existed.
        let legacy = "url: https://example.test/login\n\
                      last_auth: 2023-11-14T22:13:20Z\n\
                      earliest_cookie_expires: 2023-11-16T02:00:00Z\n";
        let meta: ProfileMeta = serde_yaml::from_str(legacy).unwrap();
        assert!(meta.allow_domains.is_empty());
        assert_eq!(meta.url, "https://example.test/login");
    }

    #[test]
    fn empty_allow_domains_is_not_written() {
        let meta = ProfileMeta {
            url: "https://example.test/".into(),
            last_auth: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            earliest_cookie_expires: None,
            allow_domains: Vec::new(),
            state_hosts: Vec::new(),
            last_refresh: None,
            writeback_abandoned: None,
        };
        let yaml = serde_yaml::to_string(&meta).unwrap();
        assert!(!yaml.contains("allow_domains"), "{yaml}");
    }

    #[test]
    fn a_login_records_the_saved_state_hosts() {
        let home = tempfile::tempdir().unwrap();
        let meta_path = home.path().join("meta.yaml");
        save_profile(
            &mut ready_handoff(),
            &home.path().join("state.json.age"),
            &meta_path,
            br#"{"cookies":[{"name":"sid","value":"s3cret","domain":".example.test","path":"/"}],"origins":[{"origin":"https://auth.example.test:8443","localStorage":[]}]}"#,
            "https://auth.example.test/login",
            &[],
            DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            &MemoryStore::default(),
            false,
        )
        .unwrap();
        let yaml = std::fs::read_to_string(meta_path).unwrap();
        assert!(
            yaml.contains("state_hosts:\n- auth.example.test\n- example.test\n"),
            "{yaml}"
        );
        assert!(!yaml.contains("s3cret") && !yaml.contains("sid"), "{yaml}");
    }

    fn ready_handoff() -> Handoff {
        let mut handoff = Handoff::new();
        handoff.start().unwrap();
        handoff.handoff().unwrap();
        handoff.continue_after_login().unwrap();
        handoff.verified().unwrap();
        handoff
    }

    const LOGIN: &[u8] = br#"{"cookies":[],"origins":[]}"#;

    /// A login must not publish while a session's write-back holds the
    /// profile lock: the write-back compared its watermark before the login
    /// landed and would otherwise overwrite it (#2360).
    #[test]
    fn a_login_waits_for_a_write_back_holding_the_profile_lock() {
        let home = tempfile::tempdir().unwrap();
        let (state_path, meta_path) = (
            crate::paths::profile_state(home.path(), "ex"),
            crate::paths::profile_meta(home.path(), "ex"),
        );
        let store = MemoryStore::default();
        let far = std::time::Instant::now() + crate::abandon::LOCK_WAIT;
        let held = crate::abandon::lock(home.path(), "ex", far)
            .unwrap()
            .unwrap();

        std::thread::scope(|s| {
            let (tx, rx) = std::sync::mpsc::channel();
            let (state_path, meta_path, store) = (&state_path, &meta_path, &store);
            s.spawn(move || {
                let mut handoff = ready_handoff();
                let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
                let got = save_profile(
                    &mut handoff,
                    state_path,
                    meta_path,
                    LOGIN,
                    "https://example.test/login",
                    &["example.test".to_owned()],
                    now,
                    store,
                    false,
                );
                tx.send(got.map(|_| ())).unwrap();
            });
            let waited = rx.recv_timeout(std::time::Duration::from_millis(300));
            assert!(waited.is_err(), "login published under a held lock");
            assert!(!state_path.exists() && !meta_path.exists());
            drop(held);
            rx.recv().unwrap().unwrap();
        });
        assert!(state_path.exists() && meta_path.exists());
    }

    /// Two first logins racing: the one that takes the lock second finds the
    /// state the first published and refuses, rather than overwriting it.
    #[test]
    fn a_first_login_does_not_overwrite_one_that_landed_first() {
        let home = tempfile::tempdir().unwrap();
        let (state_path, meta_path) = (
            crate::paths::profile_state(home.path(), "ex"),
            crate::paths::profile_meta(home.path(), "ex"),
        );
        let store = MemoryStore::default();
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let save = |replace| {
            save_profile(
                &mut ready_handoff(),
                &state_path,
                &meta_path,
                LOGIN,
                "https://example.test/login",
                &["example.test".to_owned()],
                now,
                &store,
                replace,
            )
        };
        save(false).unwrap();
        let before = std::fs::read(&state_path).unwrap();

        let msg = format!("{:#}", save(false).unwrap_err());
        assert!(msg.contains("--reauth"), "{msg}");
        assert_eq!(std::fs::read(&state_path).unwrap(), before);
        save(true).unwrap();
    }

    /// A lock that stays held past the login's deadline fails the save and
    /// writes nothing; the human can retry.
    #[test]
    fn a_login_that_cannot_take_the_lock_writes_nothing() {
        let home = tempfile::tempdir().unwrap();
        let (state_path, meta_path) = (
            crate::paths::profile_state(home.path(), "ex"),
            crate::paths::profile_meta(home.path(), "ex"),
        );
        let far = std::time::Instant::now() + crate::abandon::LOCK_WAIT;
        let _held = crate::abandon::lock(home.path(), "ex", far)
            .unwrap()
            .unwrap();
        let mut handoff = ready_handoff();

        let got = save_profile_by(
            &mut handoff,
            &state_path,
            &meta_path,
            LOGIN,
            "https://example.test/login",
            &["example.test".to_owned()],
            DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            &MemoryStore::default(),
            false,
            std::time::Instant::now() + std::time::Duration::from_millis(50),
        );

        let msg = format!("{:#}", got.unwrap_err());
        assert!(msg.contains("busy"), "{msg}");
        assert!(!state_path.exists() && !meta_path.exists());
        assert_ne!(handoff.phase(), Phase::Done);
    }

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
}
