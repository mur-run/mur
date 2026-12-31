use super::*;
use mur_common::model::{BillingMode, ModelEntry};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn role(primary: &str) -> RoleEntry {
    RoleEntry {
        primary: primary.into(),
        ..Default::default()
    }
}

/// A registry with `local` at `base_url` and `cloud` behind a loopback gateway.
fn registry(base_url: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("models.yaml");
    let entry = |provider: &str, billing| ModelEntry {
        provider: provider.into(),
        model: "seer".into(),
        base_url: Some(base_url.into()),
        billing: Some(billing),
        ..Default::default()
    };
    let mut reg = ModelRegistry::default();
    reg.models
        .insert("local".into(), entry("openai", BillingMode::Local));
    reg.models
        .insert("cloud".into(), entry("claude", BillingMode::Subscription));
    reg.save_to(&file).unwrap();
    (tmp, file)
}

fn saved(file: &Path, name: &str) -> Option<String> {
    let reg = ModelRegistry::load_from(file).unwrap();
    reg.roles.get(name).map(|r| r.primary.clone())
}

async fn server(answer: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(answer)
        .mount(&server)
        .await;
    server
}

fn says(text: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "choices": [{ "message": { "content": text } }]
    }))
}

#[tokio::test]
async fn no_role_can_name_a_model_that_is_not_in_the_registry() {
    let (_tmp, file) = registry("http://127.0.0.1:1/v1");
    for name in [MEDIA_ROLE, TRIAGE_ROLE, "maintenance"] {
        let e = set_role(&file, name, role("nope"), true).await.unwrap_err();
        assert!(e.to_string().contains("nope"), "{e}");
        assert_eq!(saved(&file, name), None);
    }
    let mut fallback = role("local");
    fallback.fallback = Some("nope".into());
    assert!(
        set_role(&file, "maintenance", fallback, true)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_media_model_is_saved_only_after_it_saw_the_picture() {
    let blind = server(says("I cannot see pictures")).await;
    let refuses =
        server(ResponseTemplate::new(400).set_body_string("images are not supported")).await;
    for (server, why) in [
        (&blind, "accepts pictures"),
        (&refuses, "images are not supported"),
    ] {
        let (_tmp, file) = registry(&format!("{}/v1", server.uri()));
        let e = set_role(&file, MEDIA_ROLE, role("local"), true)
            .await
            .unwrap_err();
        assert!(e.to_string().contains(why), "{e}");
        assert_eq!(saved(&file, MEDIA_ROLE), None);
        // The user may know better.
        set_role(&file, MEDIA_ROLE, role("local"), false)
            .await
            .unwrap();
        assert_eq!(saved(&file, MEDIA_ROLE).as_deref(), Some("local"));
    }
    let sees = server(says("Red.")).await;
    let (_tmp, file) = registry(&format!("{}/v1", sees.uri()));
    set_role(&file, MEDIA_ROLE, role("local"), true)
        .await
        .unwrap();
    assert_eq!(saved(&file, MEDIA_ROLE).as_deref(), Some("local"));
}

/// Add `id`: the entry `local`, but on the server at `uri`.
fn add_local(file: &Path, id: &str, uri: &str) {
    ModelRegistry::update(file, |reg| {
        let mut entry = reg.models["local"].clone();
        entry.base_url = Some(format!("{uri}/v1"));
        reg.models.insert(id.into(), entry);
        Ok(())
    })
    .unwrap();
}

/// It is used as soon as the primary leaves the registry, without a new test.
#[tokio::test]
async fn a_fallback_that_cannot_see_is_refused_too() {
    let sees = server(says("Red.")).await;
    let blind = server(says("I cannot see pictures")).await;
    let (_tmp, file) = registry(&format!("{}/v1", sees.uri()));
    add_local(&file, "blind", &blind.uri());
    let mut entry = role("local");
    entry.fallback = Some("blind".into());
    let e = set_role(&file, MEDIA_ROLE, entry.clone(), true)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("accepts pictures"), "{e}");
    assert_eq!(saved(&file, MEDIA_ROLE), None);
    set_role(&file, MEDIA_ROLE, entry, false).await.unwrap();
    assert_eq!(saved(&file, MEDIA_ROLE).as_deref(), Some("local"));
}

#[tokio::test]
async fn skipping_the_picture_does_not_let_a_cloud_model_in() {
    let (_tmp, file) = registry("http://127.0.0.1:1/v1");
    let mut hidden = role("local");
    hidden.fallback = Some("cloud".into());
    for entry in [role("cloud"), hidden] {
        let e = set_role(&file, MEDIA_ROLE, entry, false).await.unwrap_err();
        assert!(
            e.to_string().contains("does not run on this machine"),
            "{e}"
        );
    }
    assert_eq!(saved(&file, MEDIA_ROLE), None);
}

#[tokio::test]
async fn a_triage_model_that_cannot_be_built_here_is_saved_with_a_warning() {
    let (_tmp, file) = registry("http://example.test/v1");
    // `claude` entries are only dialled on loopback.
    let warnings = set_role(&file, TRIAGE_ROLE, role("cloud"), true)
        .await
        .unwrap();
    assert_eq!(warnings.len(), 1);
    assert_eq!(saved(&file, TRIAGE_ROLE).as_deref(), Some("cloud"));
}

#[tokio::test]
async fn a_provider_triage_can_never_use_is_refused() {
    let (_tmp, file) = registry("http://127.0.0.1:1/v1");
    ModelRegistry::update(&file, |reg| {
        let mut codex = reg.models["cloud"].clone();
        codex.provider = "codex".into();
        reg.models.insert("codex".into(), codex);
        // This one may have its key where the fleet runs.
        let mut keyed = reg.models["local"].clone();
        keyed.secret = Some(mur_common::secret::SecretRef::Env(
            "MUR_TEST_KEY_THAT_IS_NOT_SET".into(),
        ));
        reg.models.insert("keyed".into(), keyed);
        Ok(())
    })
    .unwrap();
    let e = set_role(&file, TRIAGE_ROLE, role("codex"), true)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("codex"), "{e}");
    assert_eq!(saved(&file, TRIAGE_ROLE), None);

    let warnings = set_role(&file, TRIAGE_ROLE, role("keyed"), true)
        .await
        .unwrap();
    assert_eq!(warnings.len(), 1);
    assert_eq!(saved(&file, TRIAGE_ROLE).as_deref(), Some("keyed"));
}

/// A server that can see, and is an Ollama that runs its model elsewhere.
async fn ollama_with_a_cloud_model() -> MockServer {
    let server = server(says("Red.")).await;
    let version = serde_json::json!({ "version": "0.9.0" });
    let remote = serde_json::json!({
        "remote_host": "https://ollama.com:443", "remote_model": "x"
    });
    for (verb, page, body) in [
        ("GET", "/api/version", version),
        ("POST", "/api/show", remote),
    ] {
        Mock::given(method(verb))
            .and(path(page))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }
    server
}

/// The entry does not show it; only the server knows.
#[tokio::test]
async fn every_media_model_is_checked_with_its_server_even_without_the_picture() {
    let cloud = ollama_with_a_cloud_model().await;
    let sees = server(says("Red.")).await;
    let (_tmp, file) = registry(&format!("{}/v1", sees.uri()));
    add_local(&file, "hidden", &cloud.uri());
    let mut fallback = role("local");
    fallback.fallback = Some("hidden".into());
    for entry in [role("hidden"), fallback] {
        for ask in [true, false] {
            let e = set_role(&file, MEDIA_ROLE, entry.clone(), ask)
                .await
                .unwrap_err();
            assert!(e.to_string().contains("another machine"), "{e}");
            assert_eq!(saved(&file, MEDIA_ROLE), None);
        }
    }
}

#[tokio::test]
async fn a_local_only_triage_role_refuses_a_model_that_runs_elsewhere() {
    let cloud = ollama_with_a_cloud_model().await;
    let (_tmp, file) = registry("http://127.0.0.1:1/v1");
    add_local(&file, "hidden", &cloud.uri());
    for (primary, fallback, why) in [
        ("cloud", None, "does not run on this machine"),
        ("local", Some("cloud"), "does not run on this machine"),
        ("hidden", None, "another machine"),
    ] {
        let mut entry = role(primary);
        entry.fallback = fallback.map(Into::into);
        set_role(&file, TRIAGE_ROLE, entry.clone(), true)
            .await
            .unwrap();
        ModelRegistry::update(&file, |reg| {
            reg.roles.clear();
            Ok(())
        })
        .unwrap();
        entry.privacy_local_only = true;
        let e = set_role(&file, TRIAGE_ROLE, entry, true).await.unwrap_err();
        assert!(e.to_string().contains(why), "{primary}: {e}");
        assert_eq!(saved(&file, TRIAGE_ROLE), None);
    }
    // Its server is down now; it is checked again before it is used.
    let mut local = role("local");
    local.privacy_local_only = true;
    let warnings = set_role(&file, TRIAGE_ROLE, local, true).await.unwrap();
    assert!(
        warnings.len() == 1 && warnings[0].contains("not answering"),
        "{warnings:?}"
    );
    let reg = ModelRegistry::load_from(&file).unwrap();
    assert!(reg.roles[TRIAGE_ROLE].privacy_local_only);
}

/// Like a triage model that may also run elsewhere.
#[cfg(unix)]
#[tokio::test]
async fn a_local_only_triage_role_whose_key_is_not_readable_here_is_saved_with_a_warning() {
    let (_tmp, file) = registry("http://127.0.0.1:1/v1");
    ModelRegistry::update(&file, |reg| {
        reg.models.get_mut("local").unwrap().secret = Some(mur_common::secret::SecretRef::Cmd(
            "false --token=hunter2".into(),
        ));
        Ok(())
    })
    .unwrap();
    for local_only in [true, false] {
        let mut entry = role("local");
        entry.privacy_local_only = local_only;
        let warnings = set_role(&file, TRIAGE_ROLE, entry, true).await.unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("cmd failed"), "{warnings:?}");
        assert!(!warnings[0].contains("hunter2"), "{warnings:?}");
        let reg = ModelRegistry::load_from(&file).unwrap();
        assert_eq!(reg.roles[TRIAGE_ROLE].privacy_local_only, local_only);
    }
}

#[tokio::test]
async fn a_fallback_that_is_down_is_saved_and_the_warning_says_what_was_skipped() {
    let sees = server(says("Red.")).await;
    let (_tmp, file) = registry(&format!("{}/v1", sees.uri()));
    // Port 1 is reserved and nothing listens there.
    add_local(&file, "down", "http://127.0.0.1:1");
    let mut entry = role("local");
    entry.fallback = Some("down".into());
    let warnings = set_role(&file, MEDIA_ROLE, entry, true).await.unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    for part in ["fallback `down` was saved", "not answering", "test picture"] {
        assert!(warnings[0].contains(part), "{part}: {warnings:?}");
    }
    assert_eq!(saved(&file, MEDIA_ROLE).as_deref(), Some("local"));
}

#[tokio::test]
async fn local_only_says_so_when_the_role_does_not_use_it() {
    let (_tmp, file) = registry("http://127.0.0.1:1/v1");
    let mut entry = role("cloud");
    entry.privacy_local_only = true;
    let warnings = set_role(&file, "maintenance", entry, true).await.unwrap();
    assert!(
        warnings.len() == 1 && warnings[0].contains("no effect"),
        "{warnings:?}"
    );
}

#[tokio::test]
async fn a_model_that_changes_during_the_test_is_not_saved() {
    let (_tmp, file) = registry("http://127.0.0.1:1/v1");
    let changed = file.clone();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |_: &wiremock::Request| {
            ModelRegistry::update(&changed, |reg| {
                let cloud = reg.models["cloud"].clone();
                reg.models.insert("local".into(), cloud);
                Ok(())
            })
            .unwrap();
            says("Red.")
        })
        .mount(&server)
        .await;
    ModelRegistry::update(&file, |reg| {
        reg.models.get_mut("local").unwrap().base_url = Some(format!("{}/v1", server.uri()));
        Ok(())
    })
    .unwrap();
    let e = set_role(&file, MEDIA_ROLE, role("local"), true)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("changed"), "{e}");
    assert_eq!(saved(&file, MEDIA_ROLE), None);
}

/// Nothing is sent to it now, and it is checked again before it is used.
#[tokio::test]
async fn a_media_server_that_is_down_is_only_a_warning_without_the_picture() {
    // Port 1 is reserved and nothing listens there.
    let (_tmp, file) = registry("http://127.0.0.1:1/v1");
    assert!(
        set_role(&file, MEDIA_ROLE, role("local"), true)
            .await
            .is_err()
    );
    assert_eq!(saved(&file, MEDIA_ROLE), None);
    let warnings = set_role(&file, MEDIA_ROLE, role("local"), false)
        .await
        .unwrap();
    assert!(
        warnings.len() == 1 && warnings[0].contains("not answering"),
        "{warnings:?}"
    );
    assert_eq!(saved(&file, MEDIA_ROLE).as_deref(), Some("local"));
}

/// Otherwise a model that thinks first may use up its answer on that.
#[tokio::test]
async fn the_test_picture_switches_thinking_off_the_way_ollama_expects() {
    let server = MockServer::start().await;
    let ok = |body| ResponseTemplate::new(200).set_body_json(body);
    for (verb, page, body) in [
        (
            "GET",
            "/api/version",
            serde_json::json!({ "version": "0.9.0" }),
        ),
        (
            "POST",
            "/api/show",
            serde_json::json!({ "details": {}, "capabilities": ["vision"] }),
        ),
    ] {
        Mock::given(method(verb))
            .and(path(page))
            .respond_with(ok(body))
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(wiremock::matchers::body_partial_json(
            serde_json::json!({ "reasoning_effort": "none" }),
        ))
        .respond_with(says("Red."))
        .mount(&server)
        .await;
    let (_tmp, file) = registry(&format!("{}/v1", server.uri()));
    set_role(&file, MEDIA_ROLE, role("local"), true)
        .await
        .unwrap();
    assert_eq!(saved(&file, MEDIA_ROLE).as_deref(), Some("local"));
}
