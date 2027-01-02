//! What `mur sync --quiet` still says about what it did not sync.
//!
//! Unix only: a sync also installs skills under the user's home, and Windows
//! ignores the `HOME` override that keeps this off the real one.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIST: &str = "/api/v1/workflows";

fn wf(name: &str, description: &str) -> String {
    format!("name: {name}\ndescription: {description}\ncontent: body\nsteps: []\n")
}

struct Device {
    home: tempfile::TempDir,
    server: MockServer,
}

impl Device {
    /// Workflows `edited` and `same`, both uploaded already.
    async fn synced() -> Self {
        let d = Self {
            home: tempfile::tempdir().unwrap(),
            server: MockServer::start().await,
        };
        std::fs::create_dir_all(d.file("")).unwrap();
        let mur = d.home.path().join(".mur");
        let mut config = mur_common::config::Config::default();
        config.sync.method = "cloud".into();
        config.server.url = d.server.uri();
        // Keeps the reindex after a sync off an Ollama running on this machine.
        config.embedding.ollama_endpoint = Some(d.server.uri());
        std::fs::write(
            mur.join("config.yaml"),
            serde_yaml::to_string(&config).unwrap(),
        )
        .unwrap();
        let tokens = serde_json::json!({"access_token": "t", "refresh_token": "r",
            "token_type": "Bearer", "expires_in": 3600, "user_id": "me"});
        std::fs::write(mur.join("auth.json"), tokens.to_string()).unwrap();
        for name in ["edited", "same"] {
            std::fs::write(d.file(&format!("{name}.yaml")), wf(name, "v1")).unwrap();
        }
        d.serve(list(&[])).await;
        d.sync().await;
        assert!(d.file("edited.synced").is_file() && d.file("same.synced").is_file());
        d
    }

    fn file(&self, name: &str) -> PathBuf {
        self.home.path().join(".mur/workflows").join(name)
    }

    async fn serve(&self, reply: ResponseTemplate) {
        self.server.reset().await;
        Mock::given(method("GET"))
            .and(path(LIST))
            .respond_with(reply)
            .mount(&self.server)
            .await;
        Mock::given(method("POST"))
            .and(path(LIST))
            .respond_with(ResponseTemplate::new(200))
            .mount(&self.server)
            .await;
    }

    /// The error output of a quiet sync.
    async fn sync(&self) -> String {
        let home: &Path = self.home.path();
        let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_mur"))
            .args(["sync", "--quiet"])
            .current_dir(home)
            .env("HOME", home)
            .env("MUR_HOME", home.join(".mur"))
            // A proxy must not come between `mur` and the mock server.
            .env("NO_PROXY", "127.0.0.1")
            .env("no_proxy", "127.0.0.1")
            .env_remove("MUR_SERVER_URL")
            .env_remove("MUR_TEAM_ID")
            .output()
            .await
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{err}");
        err
    }

    async fn uploaded(&self) -> Vec<String> {
        let requests = self.server.received_requests().await.unwrap();
        requests
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path() == LIST)
            .map(|r| r.body_json::<serde_json::Value>().unwrap()["name"].to_string())
            .collect()
    }
}

fn list(entries: &[(&str, &str)]) -> ResponseTemplate {
    let data: Vec<_> = entries
        .iter()
        .map(|(name, yaml)| {
            serde_json::json!({"id": name, "name": name, "user_id": "me", "yaml_content": yaml})
        })
        .collect();
    ResponseTemplate::new(200)
        .set_body_json(serde_json::json!({"data": data, "meta": {"total": data.len()}}))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_list_names_only_the_workflow_that_was_due_for_upload() {
    let d = Device::synced().await;
    d.serve(ResponseTemplate::new(500)).await;
    let quiet = d.sync().await;
    assert!(!quiet.contains("Did not upload"), "{quiet}");

    std::fs::write(d.file("edited.yaml"), wf("edited", "mine")).unwrap();
    let said = d.sync().await;
    let line = said.lines().find(|l| l.contains("Did not upload")).unwrap();
    assert!(line.ends_with(": edited"), "{line}");
    assert!(d.uploaded().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_server_version_holds_back_only_its_own_name() {
    let d = Device::synced().await;
    d.serve(list(&[("edited", "steps: ["), ("same", "steps: [")]))
        .await;
    std::fs::write(d.file("edited.yaml"), wf("edited", "mine")).unwrap();
    std::fs::write(d.file("other.yaml"), wf("other", "v1")).unwrap();
    let said = d.sync().await;
    let line = said.lines().find(|l| l.contains("Did not upload")).unwrap();
    assert!(line.ends_with(": edited"), "{line}");
    assert!(!said.contains("workflow delete"), "{said}");
    for part in ["not written locally", "run `mur update`, then `mur sync`"] {
        assert!(said.contains(part), "missing {part:?}: {said}");
    }
    assert_eq!(d.uploaded().await, ["\"other\""]);
}

/// The file is replaced before its marker is written, so a failure in between
/// must not be described as a file left alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_file_without_a_marker_is_not_called_unchanged() {
    let d = Device::synced().await;
    let newer = wf("edited", "v2");
    d.serve(list(&[("edited", &newer)])).await;
    std::fs::remove_file(d.file("edited.synced")).unwrap();
    std::fs::create_dir(d.file("edited.synced")).unwrap();
    let said = d.sync().await;
    assert_eq!(
        std::fs::read_to_string(d.file("edited.yaml")).unwrap(),
        newer
    );
    assert!(said.contains("Did not upload 1 workflow(s)"), "{said}");
    assert!(!said.contains("unchanged"), "{said}");
    assert!(d.uploaded().await.is_empty());
}

/// Nothing was uploaded, so this is said even when quiet.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_upload_is_named_and_leaves_the_file_alone() {
    let d = Device::synced().await;
    d.server.reset().await;
    for (verb, reply) in [("GET", list(&[])), ("POST", ResponseTemplate::new(409))] {
        Mock::given(method(verb))
            .and(path(LIST))
            .respond_with(reply)
            .mount(&d.server)
            .await;
    }
    let mine = wf("edited", "mine");
    std::fs::write(d.file("edited.yaml"), &mine).unwrap();
    let said = d.sync().await;
    let line = said.lines().find(|l| l.contains("Did not upload")).unwrap();
    assert!(line.contains("has not seen: edited."), "{line}");
    assert_eq!(
        std::fs::read_to_string(d.file("edited.yaml")).unwrap(),
        mine
    );
}

/// Nothing syncs until the user acts on it, so this is said even when quiet.
#[test]
fn a_git_sync_that_stopped_says_why() {
    let home = tempfile::tempdir().unwrap();
    let mur = home.path().join(".mur");
    std::fs::create_dir(&mur).unwrap();
    let mut config = mur_common::config::Config::default();
    config.sync.method = "git".into();
    config.sync.git_remote = Some(home.path().join("r.git").to_string_lossy().into());
    // Nothing listens there, which keeps the reindex off a running Ollama.
    config.embedding.ollama_endpoint = Some("http://127.0.0.1:9".into());
    std::fs::write(
        mur.join("config.yaml"),
        serde_yaml::to_string(&config).unwrap(),
    )
    .unwrap();
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&mur)
        .status()
        .unwrap();
    assert!(init.success());
    std::fs::write(mur.join(".git/MERGE_HEAD"), "").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_mur"))
        .args(["sync", "--quiet"])
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("MUR_HOME", &mur)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("is not finished"), "{said}");
}
