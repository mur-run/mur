use super::*;
use std::cell::RefCell;
use std::collections::BTreeMap;

/// In-memory Keychain. Single-threaded tests, so `RefCell` is enough.
#[derive(Default)]
struct FakeKeychain {
    items: RefCell<BTreeMap<(String, String), String>>,
}

impl FakeKeychain {
    fn with(service: &str, account: &str, value: &str) -> Self {
        let k = Self::default();
        k.items
            .borrow_mut()
            .insert((service.into(), account.into()), value.into());
        k
    }
    fn value(&self, service: &str, account: &str) -> Option<String> {
        self.items
            .borrow()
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
            .borrow_mut()
            .insert((service.into(), account.into()), value.into());
        Ok(())
    }
    async fn delete(&self, service: &str, account: &str) -> Result<(), String> {
        self.items
            .borrow_mut()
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

/// `save_to` writes `<path>.tmp` then renames; a directory in the way makes
/// the write fail while the existing registry still loads.
fn break_registry_save(path: &Path) {
    std::fs::create_dir(path.with_extension("yaml.tmp")).unwrap();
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
    break_registry_save(&path);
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
    break_registry_save(&path);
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
