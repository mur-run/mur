//! A whole sync against a server: what it uploads after the pull.

use super::workflow_pull::{HeldBack, content_hash};
use super::{DeviceSyncDirection, device_sync, push_unsynced_workflows};
use mur_common::test_env::EnvGuard;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIST: &str = "/api/v1/workflows";

fn list(ids: std::ops::Range<usize>, total: usize, yaml: &str) -> ResponseTemplate {
    let data: Vec<_> = ids
        .map(|n| serde_json::json!({"id": n.to_string(), "name": format!("wf-{n}"), "user_id": "me", "yaml_content": yaml}))
        .collect();
    ResponseTemplate::new(200)
        .set_body_json(serde_json::json!({"data": data, "meta": {"total": total}}))
}

/// Sync a device that has one local workflow, `wf-0`, never uploaded. Returns
/// how many workflows were uploaded.
async fn uploads(pages: Vec<ResponseTemplate>) -> usize {
    uploads_after(None, pages).await
}

/// Like `uploads`, but `wf-0` was edited after `last_synced` was synced.
async fn uploads_after(last_synced: Option<&str>, pages: Vec<ResponseTemplate>) -> usize {
    let server = MockServer::start().await;
    for (n, reply) in pages.into_iter().enumerate() {
        Mock::given(method("GET"))
            .and(path(LIST))
            .and(query_param("offset", (n * 100).to_string()))
            .respond_with(reply)
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path(LIST))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let home = tempfile::tempdir().unwrap();
    let mut env = EnvGuard::set([("MUR_HOME", home.path())]);
    env.unset_var("MUR_TEAM_ID");
    let mut config = mur_common::config::Config::default();
    config.sync.method = "cloud".into();
    config.server.url = server.uri();
    crate::store::config::save_config(&config).unwrap();
    crate::auth::save_tokens(&crate::auth::AuthTokens {
        access_token: "t".into(),
        refresh_token: "r".into(),
        token_type: "Bearer".into(),
        expires_in: 3600,
        user_id: Some("me".into()),
    })
    .unwrap();
    let workflows = home.path().join("workflows");
    std::fs::create_dir_all(&workflows).unwrap();
    if let Some(content) = last_synced {
        std::fs::write(workflows.join("wf-0.synced"), content_hash(content)).unwrap();
    }
    std::fs::write(workflows.join("wf-0.yaml"), "name: wf-0\nsteps: []\n").unwrap();

    device_sync(true, DeviceSyncDirection::Both, None)
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    let count = |verb: &str, at: &str| {
        let hit = |r: &&wiremock::Request| r.method.as_str() == verb && r.url.path() == at;
        requests.iter().filter(hit).count()
    };
    assert!(count("GET", LIST) > 0, "the list was never read");
    count("POST", LIST)
}

#[tokio::test]
async fn a_local_workflow_is_uploaded_after_a_complete_pull() {
    assert_eq!(uploads(vec![list(0..0, 0, "")]).await, 1);
}

#[tokio::test]
async fn nothing_is_uploaded_when_a_later_page_fails() {
    let yaml = "name: x\nsteps: []\n";
    let pages = vec![list(1..101, 130, yaml), ResponseTemplate::new(500)];
    assert_eq!(uploads(pages).await, 0);
}

#[tokio::test]
async fn a_workflow_the_server_holds_unparseable_is_not_uploaded() {
    assert_eq!(uploads(vec![list(0..1, 1, "steps: [")]).await, 0);
}

/// An upload is not parsed first, so a typo can reach the server. The fix must
/// be able to follow it, but not replace a version this device never had.
#[tokio::test]
async fn a_fix_replaces_only_the_unparseable_version_this_device_synced() {
    let broken = "steps: [";
    let server = || vec![list(0..1, 1, broken)];
    assert_eq!(uploads_after(Some(broken), server()).await, 1);
    assert_eq!(uploads_after(Some("steps: {"), server()).await, 0);
}

#[tokio::test]
async fn a_failed_pull_reports_only_the_workflows_with_changes() {
    let home = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set([("MUR_HOME", home.path())]);
    let workflows = home.path().join("workflows");
    std::fs::create_dir_all(&workflows).unwrap();
    std::fs::write(workflows.join("edited.yaml"), "a").unwrap();
    std::fs::write(workflows.join("same.yaml"), "b").unwrap();
    std::fs::write(workflows.join("same.synced"), content_hash("b")).unwrap();
    let server = MockServer::start().await;
    let not_pushed = push_unsynced_workflows(&server.uri(), "t", true, &HeldBack::All)
        .await
        .unwrap();
    assert_eq!(not_pushed.held, ["edited"]);
    assert!(not_pushed.refused.is_empty());
    assert!(server.received_requests().await.unwrap().is_empty());
}
