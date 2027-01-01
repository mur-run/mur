//! Building a client must leave the turn on the worker it runs on.
//!
//! The fallback chain builds a client for every model call. When a build
//! blocked, tokio handed the worker to another thread and the turn went on
//! there, so a long-lived agent counted tokens on ever more threads, and the
//! shared tokenizer keeps a cache for each of them.

use super::*;
use keyring::credential::{Credential, CredentialApi, CredentialBuilderApi};
use mur_common::agent::AgentProfile;
use mur_common::secret::{ENV_KEYCHAIN_ALLOW, SecretRef};
use mur_common::test_env::EnvGuard;
use std::any::Any;
use std::collections::HashSet;
use std::time::Duration;

/// How long the fake keychain takes to answer. Long enough that a blocked
/// worker is really handed on: tokio takes it back if no thread has yet.
const KEYCHAIN_DELAY: Duration = Duration::from_millis(5);
const BUILDS: usize = 8;

/// A keychain that has every item and is slow to say so.
struct SlowKeychain;

impl CredentialBuilderApi for SlowKeychain {
    fn build(
        &self,
        _target: Option<&str>,
        _service: &str,
        _user: &str,
    ) -> keyring::Result<Box<Credential>> {
        Ok(Box::new(SlowKeychain))
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl CredentialApi for SlowKeychain {
    fn set_secret(&self, _secret: &[u8]) -> keyring::Result<()> {
        Ok(())
    }
    fn get_secret(&self) -> keyring::Result<Vec<u8>> {
        std::thread::sleep(KEYCHAIN_DELAY);
        Ok(b"sk-ant-api03-TEST-NOT-A-REAL-KEY".to_vec())
    }
    fn delete_credential(&self) -> keyring::Result<()> {
        Ok(())
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// One worker, so the task has one thread to run on unless a build moves it.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn building_a_client_keeps_the_turn_on_its_worker() {
    let _env = EnvGuard::set([(ENV_KEYCHAIN_ALLOW, "1")]);
    keyring::set_default_credential_builder(Box::new(SlowKeychain));
    let uncached = SecretRef::Keychain {
        service: "mur-test".into(),
        account: "worker/KEY".into(),
    };
    let mut moved = Vec::new();
    for (provider, secret) in [
        ("anthropic", Some(uncached)),
        ("anthropic", None),
        ("openai", None),
    ] {
        let route = format!("{provider}, secret: {secret:?}");
        let entry = ModelEntry {
            provider: provider.into(),
            model: "m".into(),
            secret,
            ..Default::default()
        };
        let profile = Profile {
            inner: AgentProfile::default_for_tests(),
            agent_home: std::path::PathBuf::from("/tmp/does-not-need-to-exist"),
            digest: String::new(),
            raw_yaml: String::new(),
            system_prompt: None,
        };
        let threads = tokio::spawn(async move {
            let mut threads = HashSet::new();
            for _ in 0..BUILDS {
                build_client_from_entry(&entry, &profile, Path::new("/tmp"))
                    .await
                    .expect("the entry builds");
                // The thread the turn is on after its next wait.
                tokio::task::yield_now().await;
                threads.insert(std::thread::current().id());
            }
            threads
        })
        .await
        .unwrap();
        if threads.len() > 1 {
            moved.push(format!("{route}: {} threads", threads.len()));
        }
    }
    assert!(
        moved.is_empty(),
        "{BUILDS} builds moved the turn: {moved:#?}"
    );
}
