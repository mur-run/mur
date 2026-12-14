//! `add_models` core, split out so its failure ordering is testable without
//! the OS Keychain or the real `~/.mur/models.yaml`.
//!
//! The Keychain account is shared per provider (same as `mur model connect`),
//! so writing it changes the credential of every existing model of that
//! provider. The order below keeps a failed add from doing that:
//!
//! 1. validate everything (secret reference, wire target) and build the new
//!    entries in memory — no side effects yet;
//! 2. write the Keychain item, remembering what was there before;
//! 3. save the registry; if that fails, put the previous credential back
//!    (or delete the item if there was none).
//!
//! All three steps run under [`lock_registry`]: [`REGISTRY_WRITE`] inside this
//! process plus the cross-process `models.yaml.lock` file lock, so the `mur`
//! CLI cannot save between the load and the save either (#2827). Without it
//! two adds for the same provider can interleave and a failed add's rollback
//! restores a credential over one a concurrent add already committed.
//!
//! The `add_models` command runs this on its own spawned task, so a caller
//! that goes away cannot cut it off between the Keychain write and the
//! rollback.

use super::{Pick, SecretPlan, plan_secret, provider_base_url, resolve_wire_target};
use mur_common::model::{ModelEntry, ModelRegistry, RegistryLock};
use mur_common::route::RouteTier;
use mur_common::secret::SecretRef;
use mur_core::model_prices;
use secrecy::ExposeSecret;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The three Keychain operations `add_models` needs. Production uses the OS
/// Keychain; tests use an in-memory map.
///
/// The futures are `Send` so an add can run on its own spawned task
/// ([`add_models_detached`]) whatever store it is given.
pub(crate) trait KeychainStore: Send + Sync {
    fn get(
        &self,
        service: &str,
        account: &str,
    ) -> impl Future<Output = Result<Option<String>, String>> + Send;
    fn set(
        &self,
        service: &str,
        account: &str,
        value: &str,
    ) -> impl Future<Output = Result<(), String>> + Send;
    fn delete(
        &self,
        service: &str,
        account: &str,
    ) -> impl Future<Output = Result<(), String>> + Send;
}

/// Serializes every read-modify-write of the model registry (and the shared
/// Keychain item an add touches) among this process's tasks. Taken before
/// the file lock so tasks queue here instead of parking blocking-pool
/// threads on the flock.
#[cfg_attr(test, allow(dead_code))]
pub(crate) static REGISTRY_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The in-process mutex guarding `path`. Production has one registry and so
/// one mutex. Test builds give every registry path its own, so a test that
/// holds a lock can only be waited on by writers of its own temp registry —
/// a parallel test can never take the lock in its place.
#[cfg(not(test))]
fn registry_mutex(_path: &Path) -> &'static tokio::sync::Mutex<()> {
    &REGISTRY_WRITE
}

#[cfg(test)]
fn registry_mutex(path: &Path) -> &'static tokio::sync::Mutex<()> {
    tests::registry_mutex(path)
}

/// Both halves of the registry critical section: the in-process mutex, then
/// the cross-process file lock (blocking, so taken on the blocking pool).
/// Field order releases the file lock before the mutex.
struct Locks {
    file: RegistryLock,
    _task: tokio::sync::MutexGuard<'static, ()>,
}

/// Shared ownership of [`Locks`]. Every load/save on the blocking pool holds
/// its own clone, so if the caller's future is dropped mid-write (a cancelled
/// command) the locks are released only after the write has landed — another
/// writer can never load before it and then be overwritten by it.
pub(crate) struct RegistryGuard {
    locks: Arc<Locks>,
}

impl RegistryGuard {
    /// Load the registry on the blocking pool.
    pub(crate) async fn load(&self) -> Result<ModelRegistry, String> {
        self.on_blocking_pool(ModelRegistry::load_from).await
    }

    /// Save `reg` on the blocking pool: `save_to` can sleep through
    /// Windows rename retries, which must not stall a runtime worker.
    pub(crate) async fn save(&self, reg: &ModelRegistry) -> Result<(), String> {
        let reg = reg.clone();
        self.on_blocking_pool(move |path| {
            #[cfg(test)]
            tests::wait_at_save_gate(path);
            reg.save_to(path)
        })
        .await
    }

    async fn on_blocking_pool<T, E>(
        &self,
        op: impl FnOnce(&Path) -> Result<T, E> + Send + 'static,
    ) -> Result<T, String>
    where
        T: Send + 'static,
        E: std::fmt::Display + Send + 'static,
    {
        let locks = Arc::clone(&self.locks);
        tokio::task::spawn_blocking(move || op(locks.file.registry_path()))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    }
}

pub(crate) async fn lock_registry(path: &Path) -> Result<RegistryGuard, String> {
    #[cfg(test)]
    tests::lock_event(path, tests::LockEvent::Wanted);
    let task = registry_mutex(path).lock().await;
    #[cfg(test)]
    tests::lock_event(path, tests::LockEvent::Taken);
    let p = path.to_path_buf();
    let file = tokio::task::spawn_blocking(move || ModelRegistry::lock(&p))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("lock {}: {e}", path.display()))?;
    Ok(RegistryGuard {
        locks: Arc::new(Locks { file, _task: task }),
    })
}

/// The `add_models` command body: run the add on its own task and wait for
/// it. Dropping the returned future (a cancelled command) does not stop the
/// add, so it cannot be cut off between its Keychain write and the registry
/// save or rollback.
pub(crate) async fn add_models_detached(
    keychain: Arc<impl KeychainStore + 'static>,
    registry_path: PathBuf,
    mur_home: PathBuf,
    req: AddRequest,
) -> Result<(), String> {
    tokio::spawn(async move { add_models_with(&*keychain, &registry_path, &mur_home, req).await })
        .await
        .map_err(|e| e.to_string())?
}

pub(crate) struct OsKeychain;

impl KeychainStore for OsKeychain {
    async fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        mur_common::secret::keychain_get(service, account)
            .await
            .map(|v| v.map(|s| s.expose_secret().to_string()))
            .map_err(|e| e.to_string())
    }
    async fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String> {
        mur_common::secret::keychain_set(service, account, value)
            .await
            .map_err(|e| e.to_string())
    }
    async fn delete(&self, service: &str, account: &str) -> Result<(), String> {
        mur_common::secret::keychain_delete(service, account)
            .await
            .map_err(|e| e.to_string())
    }
}

pub(crate) struct AddRequest {
    pub provider: String,
    pub base_url: Option<String>,
    pub local: bool,
    pub secret_kind: String,
    pub secret_value: Option<String>,
    pub picks: Vec<Pick>,
}

/// A Keychain write that has happened and can be undone.
struct KeychainWrite {
    service: String,
    account: String,
    previous: Option<String>,
}

pub(crate) async fn add_models_with(
    keychain: &impl KeychainStore,
    registry_path: &Path,
    mur_home: &Path,
    req: AddRequest,
) -> Result<(), String> {
    // Held from the load to the end of any rollback: the previous credential
    // read in step 2 must still be current when step 3 restores it.
    let guard = lock_registry(registry_path).await?;
    let mut reg = guard.load().await?;
    let provider = req.provider;

    // 1. Validate and stage — nothing outside this function changes here.
    // Account is the vendor, same as `mur model connect`, so CLI and Hub
    // share one Keychain item per provider.
    let plan = plan_secret(&req.secret_kind, req.secret_value.as_deref(), &provider)?;
    // Resolve base_url: the provided value, or an existing registry entry for
    // the same provider (connected providers whose base_url is stored).
    let resolved_base_url = req.base_url.or_else(|| provider_base_url(&reg, &provider));
    // `provider` from the UI is a vendor; the registry field is a protocol.
    let (wire, resolved_base_url) = resolve_wire_target(&provider, resolved_base_url)?;
    let secret = plan.as_ref().map(|p| p.secret.clone());
    let route_tier = if req.local {
        RouteTier::Local
    } else {
        RouteTier::Frontier
    };
    for pick in req.picks {
        // Pricing still keys off the VENDOR — models.dev files DeepSeek under
        // `deepseek`, and knows nothing about the protocol used to reach it.
        let price = model_prices::lookup(mur_home, &provider, &pick.model, req.local);
        let entry = ModelEntry {
            provider: wire.to_string(),
            // Keep who makes it; `wire` only says how MUR dials it. Recorded
            // only when it adds information.
            vendor: (provider != wire).then(|| provider.clone()),
            model: pick.model.clone(),
            base_url: resolved_base_url.clone(),
            secret: secret.clone(),
            tier: Some(route_tier),
            input_cost_per_1k: price.as_ref().map(|p| p.input_per_1k),
            output_cost_per_1k: price.as_ref().map(|p| p.output_per_1k),
            context_window: price.as_ref().and_then(|p| p.context_window),
            ..Default::default()
        };
        // Non-destructive: only insert if the alias is new.
        reg.models.entry(pick.alias).or_insert(entry);
    }

    // 2. Keychain, remembering the previous value so it can be restored.
    let write = match plan {
        Some(SecretPlan {
            secret: SecretRef::Keychain { service, account },
            keychain_value: Some(key),
        }) => write_keychain(keychain, service, account, &key).await?,
        _ => None,
    };

    // 3. Registry; undo the Keychain write if it fails.
    if let Err(e) = save_registry(&guard, &reg).await {
        let mut msg = format!("save {}: {e}", registry_path.display());
        if let Some(w) = write
            && let Err(undo) = restore_keychain(keychain, &w).await
        {
            msg.push_str(&format!(
                "; restoring the previous Keychain credential {}/{} also failed: {undo}",
                w.service, w.account
            ));
        }
        return Err(msg);
    }
    Ok(())
}

/// Store `key`, returning what is needed to undo it. `None` when the item
/// already held this exact key (nothing to write, nothing to undo).
async fn write_keychain(
    keychain: &impl KeychainStore,
    service: String,
    account: String,
    key: &str,
) -> Result<Option<KeychainWrite>, String> {
    // A read failure aborts: without the old value the write could not be undone.
    let previous = keychain
        .get(&service, &account)
        .await
        .map_err(|e| format!("read Keychain {service}/{account}: {e}"))?;
    if previous.as_deref() == Some(key) {
        return Ok(None);
    }
    keychain
        .set(&service, &account, key)
        .await
        .map_err(|e| format!("store key in Keychain {service}/{account}: {e}"))?;
    Ok(Some(KeychainWrite {
        service,
        account,
        previous,
    }))
}

async fn restore_keychain(keychain: &impl KeychainStore, w: &KeychainWrite) -> Result<(), String> {
    match &w.previous {
        Some(old) => keychain.set(&w.service, &w.account, old).await,
        None => keychain.delete(&w.service, &w.account).await,
    }
}

async fn save_registry(guard: &RegistryGuard, reg: &ModelRegistry) -> Result<(), String> {
    // `save_to` uses a fresh temp name per call, so a test can no longer
    // block it from the filesystem; it injects the failure here instead.
    // Checked before the hop to the blocking pool: the flag is thread-local.
    #[cfg(test)]
    if tests::FAIL_SAVE.with(|f| f.get()) {
        return Err("injected save failure".into());
    }
    guard.save(reg).await
}

#[cfg(test)]
#[path = "add_tests.rs"]
mod tests;
