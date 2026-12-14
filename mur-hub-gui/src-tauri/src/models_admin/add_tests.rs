use super::*;
use std::cell::Cell;
use std::collections::BTreeMap;

/// In-memory Keychain. A `Mutex` only because [`KeychainStore`] is `Sync`.
#[derive(Default)]
struct FakeKeychain {
    items: std::sync::Mutex<BTreeMap<(String, String), String>>,
}

impl FakeKeychain {
    fn with(service: &str, account: &str, value: &str) -> Self {
        let k = Self::default();
        k.items
            .lock()
            .unwrap()
            .insert((service.into(), account.into()), value.into());
        k
    }
    fn value(&self, service: &str, account: &str) -> Option<String> {
        self.items
            .lock()
            .unwrap()
            .get(&(service.to_string(), account.to_string()))
            .cloned()
    }
}

impl KeychainStore for FakeKeychain {
    async fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        Ok(self.value(service, account))
    }
    async fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String> {
        self.items
            .lock()
            .unwrap()
            .insert((service.into(), account.into()), value.into());
        Ok(())
    }
    async fn delete(&self, service: &str, account: &str) -> Result<(), String> {
        self.items
            .lock()
            .unwrap()
            .remove(&(service.to_string(), account.to_string()));
        Ok(())
    }
}

const SVC: &str = super::super::KEYCHAIN_SERVICE;

/// `local: true` keeps pricing offline (the local tier short-circuits).
fn req(provider: &str, base_url: Option<&str>, key: &str) -> AddRequest {
    AddRequest {
        provider: provider.into(),
        base_url: base_url.map(str::to_string),
        local: true,
        secret_kind: "keychain".into(),
        secret_value: Some(key.into()),
        picks: vec![Pick {
            model: "new-model".into(),
            alias: "new_alias".into(),
        }],
    }
}

/// A registry with one existing model whose credential is the shared
/// `mur/<provider>` Keychain item.
fn seed_registry(dir: &Path, provider: &str) -> std::path::PathBuf {
    let path = dir.join("models.yaml");
    let mut reg = ModelRegistry::default();
    reg.models.insert(
        "existing".into(),
        ModelEntry {
            provider: provider.into(),
            model: "old-model".into(),
            secret: Some(SecretRef::Keychain {
                service: SVC.into(),
                account: provider.into(),
            }),
            ..Default::default()
        },
    );
    reg.save_to(&path).unwrap();
    path
}

thread_local! {
    /// Makes [`save_registry`] fail on this thread. The tests run on a
    /// current-thread runtime and the flag is read before the save moves to
    /// the blocking pool, so a thread-local is enough and cannot leak into a
    /// parallel test.
    pub(super) static FAIL_SAVE: Cell<bool> = const { Cell::new(false) };
}

/// The existing registry still loads; only the save fails.
fn break_registry_save() {
    FAIL_SAVE.with(|f| f.set(true));
}

fn unbreak_registry_save() {
    FAIL_SAVE.with(|f| f.set(false));
}

#[tokio::test]
async fn invalid_wire_target_leaves_existing_credential_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed_registry(dir.path(), "deepseek");
    let kc = FakeKeychain::with(SVC, "deepseek", "sk-old");

    // deepseek speaks the OpenAI protocol and has no base URL → refused.
    let err = add_models_with(&kc, &path, dir.path(), req("deepseek", None, "sk-new"))
        .await
        .unwrap_err();

    assert!(err.contains("base URL"), "{err}");
    assert_eq!(kc.value(SVC, "deepseek").as_deref(), Some("sk-old"));
}

#[tokio::test]
async fn invalid_env_reference_never_touches_the_keychain() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed_registry(dir.path(), "anthropic");
    let kc = FakeKeychain::with(SVC, "anthropic", "sk-old");
    let mut r = req("anthropic", None, "sk-pasted-key");
    r.secret_kind = "env".into();

    assert!(add_models_with(&kc, &path, dir.path(), r).await.is_err());
    assert_eq!(kc.value(SVC, "anthropic").as_deref(), Some("sk-old"));
}

#[tokio::test]
async fn registry_save_failure_restores_the_previous_credential() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed_registry(dir.path(), "anthropic");
    break_registry_save();
    let kc = FakeKeychain::with(SVC, "anthropic", "sk-old");

    let err = add_models_with(&kc, &path, dir.path(), req("anthropic", None, "sk-new"))
        .await
        .unwrap_err();

    assert!(err.contains("save"), "{err}");
    assert_eq!(kc.value(SVC, "anthropic").as_deref(), Some("sk-old"));
    let reg = ModelRegistry::load_from(&path).unwrap();
    assert!(!reg.models.contains_key("new_alias"));
}

#[tokio::test]
async fn registry_save_failure_removes_a_credential_that_did_not_exist() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("models.yaml");
    break_registry_save();
    let kc = FakeKeychain::default();

    assert!(
        add_models_with(&kc, &path, dir.path(), req("anthropic", None, "sk-new"))
            .await
            .is_err()
    );
    assert_eq!(kc.value(SVC, "anthropic"), None);
}

#[tokio::test]
async fn successful_add_stores_key_in_keychain_and_only_the_reference_in_registry() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed_registry(dir.path(), "anthropic");
    let kc = FakeKeychain::with(SVC, "anthropic", "sk-old");

    add_models_with(&kc, &path, dir.path(), req("anthropic", None, "sk-new"))
        .await
        .unwrap();

    assert_eq!(kc.value(SVC, "anthropic").as_deref(), Some("sk-new"));
    let body = std::fs::read_to_string(&path).unwrap();
    assert!(!body.contains("sk-new"), "key leaked into models.yaml");
    let reg = ModelRegistry::load_from(&path).unwrap();
    assert!(reg.models.contains_key("existing"));
    assert!(matches!(
        reg.models["new_alias"].secret,
        Some(SecretRef::Keychain { ref account, .. }) if account == "anthropic"
    ));
}

/// Keychain whose `set` of one value parks until released, and which runs a
/// hook on every `set`. Lets a test pin the exact interleaving of two adds.
struct GatedKeychain {
    inner: FakeKeychain,
    park_on: String,
    parked: tokio::sync::Notify,
    release: tokio::sync::Notify,
    on_set: Box<dyn Fn(&str) + Send + Sync>,
}

impl KeychainStore for GatedKeychain {
    async fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        self.inner.get(service, account).await
    }
    async fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String> {
        self.inner.set(service, account, value).await?;
        (self.on_set)(value);
        if value == self.park_on {
            self.parked.notify_one();
            self.release.notified().await;
        }
        Ok(())
    }
    async fn delete(&self, service: &str, account: &str) -> Result<(), String> {
        self.inner.delete(service, account).await
    }
}

/// Add A writes `sk-a` and parks; add B for the same provider is started;
/// then A's registry save fails and A rolls back. B must end up with its own
/// credential — A's rollback may not undo a write that B already committed.
#[tokio::test(flavor = "current_thread")]
async fn failed_add_does_not_roll_back_a_concurrent_successful_add() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed_registry(dir.path(), "anthropic");
    let kc = GatedKeychain {
        inner: FakeKeychain::with(SVC, "anthropic", "sk-old"),
        park_on: "sk-a".into(),
        parked: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        // A's rollback writes `sk-old` back; un-break the save at that point
        // so whatever runs after A can save normally.
        on_set: Box::new(move |v| {
            if v == "sk-old" {
                unbreak_registry_save();
            }
        }),
    };

    let mut ra = req("anthropic", None, "sk-a");
    ra.picks[0].alias = "alias_a".into();
    let mut rb = req("anthropic", None, "sk-b");
    rb.picks[0].alias = "alias_b".into();

    let a = add_models_with(&kc, &path, dir.path(), ra);
    let driver = async {
        // A has written `sk-a` and is parked before its registry save.
        kc.parked.notified().await;
        let b = add_models_with(&kc, &path, dir.path(), rb);
        let release_a = async {
            // Let B run as far as it can while A is parked.
            for _ in 0..200 {
                tokio::task::yield_now().await;
            }
            break_registry_save();
            kc.release.notify_one();
        };
        tokio::join!(b, release_a).0
    };
    let (ra, rb) = tokio::join!(a, driver);

    assert!(ra.is_err(), "A's save was meant to fail");
    assert!(rb.is_ok(), "B should succeed: {rb:?}");
    assert_eq!(kc.inner.value(SVC, "anthropic").as_deref(), Some("sk-b"));
    let reg = ModelRegistry::load_from(&path).unwrap();
    assert!(reg.models.contains_key("alias_b"));
    assert!(!reg.models.contains_key("alias_a"));
}

type SaveGate = (
    std::path::PathBuf,
    tokio::sync::oneshot::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);

/// Saves to a gated path park on the blocking pool until released. Keyed by
/// path, so tests running in parallel never see each other's gate.
static SAVE_GATES: std::sync::Mutex<Vec<SaveGate>> = std::sync::Mutex::new(Vec::new());

/// Called by [`RegistryGuard::save`] on the blocking pool. Gates only the
/// first save to `path`.
pub(super) fn wait_at_save_gate(path: &Path) {
    let gate = {
        let mut gates = SAVE_GATES.lock().unwrap();
        let i = gates.iter().position(|(p, ..)| p == path);
        i.map(|i| gates.swap_remove(i))
    };
    if let Some((_, reached, release)) = gate {
        let _ = reached.send(());
        let _ = release.recv();
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum LockEvent {
    /// About to wait for the in-process registry mutex.
    Wanted,
    /// Got it.
    Taken,
}

/// Every [`LockEvent`], keyed by registry path so parallel tests never see
/// each other's events.
static LOCK_EVENTS: std::sync::Mutex<Vec<(std::path::PathBuf, LockEvent)>> =
    std::sync::Mutex::new(Vec::new());

/// Called by [`lock_registry`] around its wait for the in-process mutex.
pub(super) fn lock_event(path: &Path, event: LockEvent) {
    LOCK_EVENTS
        .lock()
        .unwrap()
        .push((path.to_path_buf(), event));
}

/// One in-process registry mutex per registry path; see
/// [`super::registry_mutex`]. Leaked: a handful per test run.
static REGISTRY_MUTEXES: std::sync::Mutex<
    Vec<(std::path::PathBuf, &'static tokio::sync::Mutex<()>)>,
> = std::sync::Mutex::new(Vec::new());

pub(super) fn registry_mutex(path: &Path) -> &'static tokio::sync::Mutex<()> {
    let mut all = REGISTRY_MUTEXES.lock().unwrap();
    if let Some((_, m)) = all.iter().find(|(p, _)| p == path) {
        return m;
    }
    let m: &'static _ = Box::leak(Box::new(tokio::sync::Mutex::const_new(())));
    all.push((path.to_path_buf(), m));
    m
}

fn lock_events(path: &Path, event: LockEvent) -> usize {
    LOCK_EVENTS
        .lock()
        .unwrap()
        .iter()
        .filter(|(p, e)| p == path && *e == event)
        .count()
}

/// A writer is cancelled while its save is running on the blocking pool. The
/// next writer must not get the lock until that save has landed — otherwise
/// it loads the old file and the late save overwrites what it wrote.
#[tokio::test(flavor = "current_thread")]
async fn cancelled_save_keeps_the_lock_until_the_write_lands() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed_registry(dir.path(), "anthropic");
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    SAVE_GATES
        .lock()
        .unwrap()
        .push((path.clone(), reached_tx, release_rx));

    let insert = |reg: &mut ModelRegistry, alias: &str| {
        reg.models.insert(alias.into(), ModelEntry::default());
    };
    let first = tokio::spawn({
        let path = path.clone();
        async move {
            let guard = lock_registry(&path).await.unwrap();
            let mut reg = guard.load().await.unwrap();
            insert(&mut reg, "first");
            guard.save(&reg).await
        }
    });
    reached_rx.await.unwrap();
    // Cancel the caller mid-save: its guard is dropped, the save is not.
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());

    let second = tokio::spawn({
        let path = path.clone();
        async move {
            let guard = lock_registry(&path).await.unwrap();
            let mut reg = guard.load().await.unwrap();
            insert(&mut reg, "second");
            guard.save(&reg).await
        }
    });
    // On this current-thread runtime the second writer yields only once its
    // lock request is Pending: had the lock been free it would already have
    // taken it in the same poll. So no sleep is needed to know it is waiting.
    // The mutex is this registry's own (test builds key it by path), so the
    // only holder it can be waiting on is the cancelled save.
    while lock_events(&path, LockEvent::Wanted) < 2 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        lock_events(&path, LockEvent::Taken),
        1,
        "second writer got the lock while the cancelled save was still running"
    );
    release_tx.send(()).unwrap();
    second.await.unwrap().unwrap();

    let reg = ModelRegistry::load_from(&path).unwrap();
    assert!(
        reg.models.contains_key("first"),
        "the cancelled save never landed"
    );
    assert!(
        reg.models.contains_key("second"),
        "the late save overwrote the next writer"
    );
}

/// Thread-safe Keychain whose `set` of one value parks until released, and
/// which signals once the previous credential has been written back.
struct ParkingKeychain {
    items: std::sync::Mutex<BTreeMap<(String, String), String>>,
    park_on: String,
    restore_to: String,
    parked: tokio::sync::Notify,
    release: tokio::sync::Notify,
    restored: tokio::sync::Notify,
}

impl ParkingKeychain {
    fn value(&self, service: &str, account: &str) -> Option<String> {
        self.items
            .lock()
            .unwrap()
            .get(&(service.to_string(), account.to_string()))
            .cloned()
    }
}

impl KeychainStore for ParkingKeychain {
    async fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        Ok(self.value(service, account))
    }
    async fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String> {
        self.items
            .lock()
            .unwrap()
            .insert((service.into(), account.into()), value.into());
        if value == self.park_on {
            self.parked.notify_one();
            self.release.notified().await;
        }
        if value == self.restore_to {
            self.restored.notify_one();
        }
        Ok(())
    }
    async fn delete(&self, service: &str, account: &str) -> Result<(), String> {
        self.items
            .lock()
            .unwrap()
            .remove(&(service.to_string(), account.to_string()));
        Ok(())
    }
}

/// The command is cancelled after its Keychain write and before the registry
/// save. The save then fails, and the detached add must still put the
/// previous credential back — a dropped command may not strand the new key.
#[tokio::test(flavor = "current_thread")]
async fn cancelled_add_still_restores_the_keychain_when_the_save_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed_registry(dir.path(), "anthropic");
    let kc = Arc::new(ParkingKeychain {
        items: std::sync::Mutex::new(BTreeMap::from([(
            (SVC.to_string(), "anthropic".to_string()),
            "sk-old".to_string(),
        )])),
        park_on: "sk-new".into(),
        restore_to: "sk-old".into(),
        parked: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        restored: tokio::sync::Notify::new(),
    });
    // Thread-local; the detached add runs on this same current-thread runtime.
    break_registry_save();

    // The `add_models` command body, with a test Keychain.
    let command = tokio::spawn(add_models_detached(
        Arc::clone(&kc),
        path.clone(),
        dir.path().to_path_buf(),
        req("anthropic", None, "sk-new"),
    ));
    kc.parked.notified().await;
    command.abort();
    assert!(command.await.unwrap_err().is_cancelled());

    kc.release.notify_one();
    let restored =
        tokio::time::timeout(std::time::Duration::from_secs(10), kc.restored.notified()).await;
    unbreak_registry_save();
    assert!(
        restored.is_ok(),
        "the cancelled add never restored the previous credential"
    );
    assert_eq!(kc.value(SVC, "anthropic").as_deref(), Some("sk-old"));
    let reg = ModelRegistry::load_from(&path).unwrap();
    assert!(!reg.models.contains_key("new_alias"));
}
