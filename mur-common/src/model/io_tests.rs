use super::*;
use tempfile::tempdir;

#[test]
fn load_returns_empty_when_file_missing() {
    let dir = tempdir().unwrap();
    let r = ModelRegistry::load_from(&dir.path().join("nope.yaml")).unwrap();
    assert_eq!(r.models.len(), 0);
    assert_eq!(r.schema_version, 1);
}

#[test]
fn save_then_load_round_trips() {
    let dir = tempdir().unwrap();
    let p = dir.path().join("models.yaml");
    let mut r = ModelRegistry::default();
    r.models.insert(
        "x".into(),
        ModelEntry {
            provider: "ollama".into(),
            model: "llama3.2:3b".into(),
            base_url: None,
            secret: None,
            capabilities: vec![],
            params: serde_json::Value::Null,
            tier: None,
            cost_per_1k_tokens: None,
            input_cost_per_1k: None,
            output_cost_per_1k: None,
            context_window: None,
            priced_at: None,
            ..Default::default()
        },
    );
    r.save_to(&p).unwrap();
    let r2 = ModelRegistry::load_from(&p).unwrap();
    assert_eq!(r, r2);
}

#[test]
fn save_uses_atomic_rename() {
    let dir = tempdir().unwrap();
    let p = dir.path().join("models.yaml");
    ModelRegistry::default().save_to(&p).unwrap();
    assert_only_registry_files(dir.path());
}

/// Nothing but the registry and its lock sidecar may remain: a leftover
/// `*.tmp` means a save left its temp file behind.
fn assert_only_registry_files(dir: &std::path::Path) {
    let names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    for n in &names {
        assert!(
            n == "models.yaml" || n == "models.yaml.lock",
            "unexpected file left behind: {n} (all: {names:?})"
        );
    }
}

fn entry(model: &str) -> ModelEntry {
    ModelEntry {
        provider: "ollama".into(),
        model: model.into(),
        ..Default::default()
    }
}

/// Threads in one process, but each opens its own lock-file handle, so this
/// exercises the cross-process flock path rather than an in-process mutex.
#[test]
fn concurrent_updates_keep_every_model() {
    const WRITERS: usize = 8;
    let dir = tempdir().unwrap();
    let p = dir.path().join("models.yaml");
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(WRITERS));
    let handles: Vec<_> = (0..WRITERS)
        .map(|i| {
            let p = p.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                ModelRegistry::update(&p, |reg| {
                    // Widen the load→save window so an unlocked
                    // implementation would reliably lose updates.
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    reg.models
                        .insert(format!("m{i}"), entry(&format!("model-{i}")));
                    Ok(())
                })
                .unwrap();
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let reg = ModelRegistry::load_from(&p).unwrap();
    let keys: Vec<_> = reg.models.keys().cloned().collect();
    assert_eq!(keys.len(), WRITERS, "lost update: {keys:?}");
    assert_only_registry_files(dir.path());
}

#[test]
fn concurrent_saves_never_collide_on_the_temp_file() {
    const WRITERS: usize = 16;
    let dir = tempdir().unwrap();
    let p = dir.path().join("models.yaml");
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(WRITERS));
    let handles: Vec<_> = (0..WRITERS)
        .map(|i| {
            let p = p.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let mut reg = ModelRegistry::default();
                reg.models.insert(format!("m{i}"), entry("x"));
                barrier.wait();
                // Unlocked on purpose: every save must still succeed.
                reg.save_to(&p)
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap().expect("a concurrent save failed");
    }
    // The survivor is one whole registry, not a torn mix.
    assert_eq!(ModelRegistry::load_from(&p).unwrap().models.len(), 1);
    assert_only_registry_files(dir.path());
}

#[test]
fn update_error_leaves_the_file_untouched() {
    let dir = tempdir().unwrap();
    let p = dir.path().join("models.yaml");
    ModelRegistry::update(&p, |reg| {
        reg.models.insert("keep".into(), entry("x"));
        Ok(())
    })
    .unwrap();
    let before = std::fs::read_to_string(&p).unwrap();
    let err = ModelRegistry::update::<()>(&p, |reg| {
        reg.models.clear();
        anyhow::bail!("refused")
    });
    assert!(err.is_err());
    assert_eq!(std::fs::read_to_string(&p).unwrap(), before);
}

#[test]
fn lock_path_is_a_sidecar() {
    let p = std::path::Path::new("/x/models.yaml");
    assert_eq!(
        registry_lock_path(p),
        std::path::Path::new("/x/models.yaml.lock")
    );
}

mod retry {
    use super::super::io::{PERSIST_RETRIES, retry_permission_denied};
    use std::io::{Error, ErrorKind};
    use std::time::Duration;

    fn denied() -> Error {
        Error::from(ErrorKind::PermissionDenied)
    }

    #[test]
    fn succeeds_after_transient_permission_denied() {
        let mut sleeps = Vec::new();
        let out = retry_permission_denied(
            0u32,
            |n| if n < 3 { Err((denied(), n + 1)) } else { Ok(n) },
            |d| sleeps.push(d),
        )
        .unwrap();
        assert_eq!(out, 3);
        assert_eq!(sleeps.len(), 3);
        assert!(sleeps.windows(2).all(|w| w[0] < w[1]), "backoff grows");
    }

    #[test]
    fn gives_up_after_the_retry_budget() {
        let mut calls = 0u32;
        let mut slept = Duration::ZERO;
        let err = retry_permission_denied(
            (),
            |()| -> Result<(), _> {
                calls += 1;
                Err((denied(), ()))
            },
            |d| slept += d,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert_eq!(calls, PERSIST_RETRIES + 1);
        assert!(slept > Duration::ZERO);
    }

    #[test]
    fn other_errors_are_not_retried() {
        let mut calls = 0u32;
        let err = retry_permission_denied(
            (),
            |()| -> Result<(), _> {
                calls += 1;
                Err((Error::from(ErrorKind::NotFound), ()))
            },
            |_| panic!("must not sleep"),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
        assert_eq!(calls, 1);
    }
}
