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
